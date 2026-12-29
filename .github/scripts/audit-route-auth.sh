#!/usr/bin/env bash
# audit-route-auth.sh — pin the auth posture of every temper-api route.
#
# WHY THIS EXISTS
# ---------------
# temper-api's routes live in per-group files under crates/temper-api/src/routes/, and the route
# TABLE in that module's mod.rs maps every group to its auth tier; the tier's middleware stack is
# applied in exactly one place (apply_tier). The table's rows are data, and this script asserts
# them — the group set and each row's tier:
#
#   GROUP                        TIER                          PRECONDITIONS  ANONYMOUS  POSTURE
#   ---------------------------  ----------------------------  -------------  ---------  --------------------------------------------------------------
#   auth_only_routes             HumanAuthOnly                 Refused        Refused    require_auth + refuse_machine         (JWT — an authenticated person)
#   auth_only_status_routes      AuthOnly                      Refused        Refused    require_auth                          (JWT — person or machine: profile GET only)
#   gated_routes                 Gated                         Refused        Refused    require_auth + require_system_access  (JWT + system access)
#   admin_routes                 HumanGated                    Refused        Refused    gated stack + refuse_machine          (+ &SystemAdmin proof in every service)
#   public_routes                Public                        Exempt         Public     (none)                                by-design public: /health
#   blob_commit_routes           Gated (+ inner body limit)    Refused        Refused    same stack as gated_routes
#   blob_segment_routes          Gated (+ inner body limit)    Refused        Refused    same stack as gated_routes
#   blob_write_routes            Gated                         Refused        Refused    same stack as gated_routes
#   shape_declare_routes         Gated (+ inner body limit)    Refused        Refused    same stack as gated_routes
#   search_routes                Gated                         Refused        Refused    same stack as gated_routes
#   query_routes                 Gated (+ inner body limit)    Refused        Refused    same stack as gated_routes
#   ingest_routes                Gated                         Refused        Refused    same stack as gated_routes
#   graph_routes                 Gated                         Refused        Refused    same stack as gated_routes
#   list_routes                  Gated                         Refused        Refused    same stack as gated_routes
#   resource_write_routes        Gated                         Refused        Refused    same stack as gated_routes
#   embed_internal_routes        CronSecret                    Exempt         Refused    require_cron_secret                   host pin + EMBED_DISPATCH_SECRET
#   internal_routes              InternalHmac(Reconcile)       Refused        Refused    require_internal_signature            HMAC (INTERNAL_RECONCILE_SECRET)
#   slack_link_internal_routes   InternalHmac(SlackLink)       Refused        Refused    require_slack_link_signature          HMAC (SLACK_LINK_SECRET)
#   slack_mint_internal_routes   InternalHmac(SlackMint)       Refused        Refused    require_slack_mint_signature          HMAC (SLACK_MINT_SECRET)
#   slack_link_public_routes     SelfGated                     Exempt         Public     (none)                                by-design public: PKCE+state callback, Origin+sealed form
#   webhook_intake_routes        BrokerAttested                Refused        Refused    require_broker_attestation            broker RS256 attestation (headers only)
#
# ANONYMOUS is the row's `anonymous:` designation (routes::Anonymous): Refused means every answer to
# an unauthenticated caller is the uniform refusal, an unmounted method included; Public carries its
# reviewed reason on the row, and only the two by-design public groups hold it. The unmatched path's
# posture is declared beside the table (FALLBACK, INTERNAL_FALLBACK, REFUSED_PREFIXES) and pinned
# below with the rows.
#
# RATE_LIMIT is the row's `rate_limit:` designation (the per-principal budget, a
# temper_services::rate_limit::PrincipalDoor, or None). The three blob write groups carry
# Some(PrincipalDoor::BlobWrite); search_routes, query_routes, ingest_routes, graph_routes,
# list_routes and resource_write_routes each carry their own door; every other row carries None. It
# is part of each pinned row, its placement (inside mount_group, before apply_tier, so inner to
# every gate) is asserted below, and which handlers each budgeted group mounts is pinned by (b1).
#
# PRECONDITIONS is the row's `preconditions:` designation (routes::Preconditions): Refused applies
# the If-Match / If-None-Match / If-Unmodified-Since refusal INNERMOST in the tier stack, after
# every gate; Exempt carries its reviewed reason on the row. The designation is part of each pinned row below,
# and the placement (inside mount_group, never in apply_transport_layers) is asserted after them.
#
# On webhook_intake_routes: the caller is Vercel Connect forwarding a third-party system's event.
# It is not a temper principal, holds no temper token, and never will -- require_auth is not a
# tightening available here, it is a category error. Its compensating control is the BrokerAttested
# tier layer (require_broker_attestation): CredentialBroker::verify_inbound performs RS256-over-JWKS with set_required_spec_claims,
# asserts issuer/audience, asserts the anti-decoy client_id ("api-connex"), and reads the connector
# from the SIGNED trigger claim rather than the unsigned x-trigger-* mirror headers. The anti-decoy
# assertion is load-bearing and non-obvious: the attestation is claim-for-claim identical to the
# deployment's OWN ambient x-vercel-oidc-token except for client_id and trigger, and that ambient
# token rides on every inbound request -- so a verifier that stops at "valid Vercel OIDC token
# naming our project" accepts the deployment's own identity as a forged webhook.
#
# It is a group of its own rather than a route on embed_internal_routes because the controls are
# different in kind, not merely in key: that group compares a shared secret temper issued, this one
# verifies a third party's signature against a remote JWKS. The baseline's job is that each entry
# names the control it actually carries, and one shared group would blur exactly that.
#
# Its gate, like the cron doors' (CronSecret), is a tier LAYER, not a call in the handler: a layer
# wraps the method router's fallback and every extractor, so no 405-with-Allow, no extractor 400 and
# no body read answers an unattested caller before the gate does. Both get tier-stack assertions
# below. The baseline diff (c) fails a second handler added to either group until reviewed; it is
# keyed on group and handler, so a second path to the same handler is caught instead by the route
# pins in temper-api (the cron group's nine paths in embed_internal's tests, the intake's one POST
# in routes::tests::the_intake_is_one_post_route).
#
# On slack_mint_internal_routes specifically: it is a THIRD signature group rather than a route on
# slack_link_internal_routes because the keys must differ. Link-state answers "is this principal
# linked?"; the mint route vends an act-as-the-human access token carrying that human's FULL reach
# (resources_visible_to takes a profile and nothing else — there is no narrowing behind it). One
# shared key would make compromise of the cheap capability yield the expensive one. Its signature
# gate is ALSO the only thing enforcing "naming a principal must not be sufficient to mint its
# token" — mint_access_token authorizes nothing itself — so a lost layer here is not a downgrade
# to authenticated-but-broad, it is act-as-any-user.
#
# A route added to auth_only/gated is authenticated by construction — safe, no review needed. WHO it
# admits is a separate question, pinned by (d), (e) and (f): a person, or (opted in) a machine.
# A route added to any of the OTHER groups is not bearer-authenticated (public, a shared secret,
# a signature, a broker attestation, or a handler's own check) and MUST be reviewed: does it
# really carry its compensating control? This script freezes the set of routes in those
# review-required groups, and asserts the table's rows and tier stacks are still present, so:
#   - a new unauthenticated/self-gated/signature route FAILS until acknowledged,
#   - a silently deleted auth layer FAILS immediately,
#   - a group's tier quietly changed FAILS immediately.
# Auth-covered routes (auth_only/gated) grow freely and never trip this.
# See internal/development/security-audit-playbook.md § 1.
#
# USAGE
#   .github/scripts/audit-route-auth.sh          # verify (CI mode)
#   .github/scripts/audit-route-auth.sh --list   # print current review-required routes
#   UPDATE_BASELINE=1 .github/scripts/audit-route-auth.sh   # rewrite baseline after review
#
# ROUTES_FILE may be overridden to point at a single file OR a directory of them (a fixture copy
# of the routes module — see test-audit-route-auth.sh). Under a fixture the baseline diff (c) will
# of course disagree, which is why the test harness asserts on the FAIL MESSAGE, not just the exit
# code.

set -euo pipefail
cd "$(git rev-parse --show-toplevel)"

ROUTES="${ROUTES_FILE:-crates/temper-api/src/routes}"

# Resolve ROUTES to the list of .rs files to scan: a directory's *.rs (sorted, so group
# attribution is deterministic), or the one file named.
if [ -d "$ROUTES" ]; then
  ROUTES_FILES="$(find "$ROUTES" -maxdepth 1 -name '*.rs' | sort)"
elif [ -f "$ROUTES" ]; then
  ROUTES_FILES="$ROUTES"
else
  echo "audit-route-auth: FAIL — routes source not found: $ROUTES" >&2
  exit 1
fi

# The app builders in routes/mod.rs, and which of them must mount the table. Every
# signature-gated group is served by BOTH builders (see create_internal_app's doc comment: the
# split exists only for Vercel's per-function maxDuration), so both mounts are load-bearing.
APP_BUILDERS='create_app create_internal_app'

# Groups whose routes are authenticated by construction (a require_auth layer). They grow freely.
AUTH_COVERED='auth_only_routes|auth_only_status_routes|gated_routes|admin_routes|query_routes|blob_segment_routes|blob_commit_routes|blob_write_routes|shape_declare_routes|search_routes|ingest_routes|graph_routes|list_routes|resource_write_routes'
# Groups whose routes are NOT behind require_auth — every entry is a reviewed compensating control.
REVIEW_GROUPS='public_routes|embed_internal_routes|internal_routes|slack_link_internal_routes|slack_mint_internal_routes|slack_link_public_routes|webhook_intake_routes'

# Reviewed baseline: <group>\t<handler> for every route in a REVIEW group. Each is unauthenticated
# at the middleware and carries its own control (see the table above). A change here means a new or
# removed unauthenticated/self-gated/signature route — confirm the control, then UPDATE_BASELINE=1.
read -r -d '' BASELINE <<'EOF' || true
embed_internal_routes	handlers::as_reap::reap_as_tables
embed_internal_routes	handlers::embed::dispatch
embed_internal_routes	handlers::embed::warm
embed_internal_routes	handlers::erasure::drain
embed_internal_routes	handlers::internal_call_health::check_internal_calls
embed_internal_routes	handlers::region::dispatch
embed_internal_routes	handlers::sensitivity_sweep::sweep
embed_internal_routes	handlers::shape_reconcile::dispatch
embed_internal_routes	handlers::slack_disconnect::reap_intents
internal_routes	handlers::internal_saml::reconcile
internal_routes	handlers::internal_saml::resolve_principal
public_routes	handlers::health::health_check
slack_link_internal_routes	handlers::slack_link::slack_link_state
slack_mint_internal_routes	handlers::slack_mint::slack_mint
slack_link_public_routes	handlers::slack_link::callback
slack_link_public_routes	handlers::slack_link::confirm
webhook_intake_routes	handlers::webhook_intake::receive
EOF

# The gated↔auth_only widening boundary: auth_only is the ONE auth-covered group a handler can
# move into from gated to SILENTLY DROP the system-access gate while keeping JWT auth (moves the
# other way — into a REVIEW group — trip the review baseline above; gated itself grows freely by
# design, so freezing ITS set would trip on every new documented route). Baseline auth_only's
# handler set: a handler ADDED here (a gated→auth_only move among them) fails until acknowledged.
read -r -d '' AUTH_ONLY_BASELINE <<'EOF' || true
auth_only_routes	handlers::access::create_request
auth_only_routes	handlers::access::create_review_request
auth_only_routes	handlers::access::get_own_request
auth_only_routes	handlers::access::get_settings
auth_only_routes	handlers::access::withdraw_request
auth_only_routes	handlers::invitations::accept
auth_only_routes	handlers::invitations::count_mine
auth_only_routes	handlers::invitations::decline
auth_only_routes	handlers::invitations::list_mine
auth_only_routes	handlers::profiles::list_auth_links
auth_only_routes	handlers::profiles::update
auth_only_routes	handlers::slack_disconnect::disconnect_me
EOF

# The one machine-admitting self-service group. Its tier is plain AuthOnly, so a handler added here
# is reachable by a machine with no system-access gate — the narrowest door, pinned to one handler.
read -r -d '' AUTH_ONLY_STATUS_BASELINE <<'EOF' || true
auth_only_status_routes	handlers::profiles::get
EOF

# Every (sub-router group, handler) pair declared in the routes module, keyed on the handler ident
# (stable across single-line and multi-line `.route(` / `routes!(` forms). Each group fn lives in
# its own file with its comments, so attribution is per-file and exact.
extract() {
  awk '
    function grpname(s,   r){ if (match(s,/fn [a-z_]+_routes\(/)){ r=substr(s,RSTART+3); sub(/\(.*/,"",r); return r } return "" }
    { g=grpname($0); if(g!=""){grp=g; next} }
    /^(pub )?fn (create_app|create_internal_app|openapi_spec|apply_transport_layers|cors_layer|fallback_handler|apply_tier|mount_group|route_table)/ { grp="_x_"; next }
    grp=="_x_" || grp=="" { next }
    { s=$0; while (match(s,/handlers::[a-z_]+::[a-z_]+/)) { print grp"\t"substr(s,RSTART,RLENGTH); s=substr(s,RSTART+RLENGTH) } }
  ' $ROUTES_FILES | sort -u
}

ALL="$(extract)"
REVIEW_CURRENT="$(printf '%s\n' "$ALL" | grep -E "^($REVIEW_GROUPS)"$'\t' || true)"

if [[ "${1:-}" == "--list" ]]; then
  printf '%s\n' "$REVIEW_CURRENT"
  exit 0
fi

fail=0

# (a) An unknown sub-router group = a group with no known posture. Fail: its layer wiring is unreviewed.
UNKNOWN_GROUPS="$(printf '%s\n' "$ALL" | cut -f1 | sort -u | grep -Ev "^($AUTH_COVERED|$REVIEW_GROUPS)$" || true)"
if [[ -n "$UNKNOWN_GROUPS" ]]; then
  echo "audit-route-auth: FAIL — sub-router group(s) with UNKNOWN auth posture:" >&2
  printf '  %s\n' $UNKNOWN_GROUPS >&2
  echo "  Add a table row for it in routes/mod.rs (with a tier), then add it to AUTH_COVERED" >&2
  echo "  or REVIEW_GROUPS here after confirming the tier." >&2
  fail=1
fi

# (b) The table's rows and tier stacks must still be present — guards against a silently deleted
#     auth layer or a quietly changed tier.
#
# The pre-table form of this check grepped each app builder's body for each layer's name, sliced
# per builder, because the layers were mounted SEPARATELY in create_app and create_internal_app and
# deleting one mount left the name present elsewhere. The table made that regression structurally
# impossible — both builders mount the same rows through the same apply_tier — and moved the
# surface: now a layer can be lost from a TIER stack, a tier can be changed on a ROW, or a builder
# can stop consuming the table. Each is asserted explicitly.

# Print the body of function NAME from the routes module: its signature line through the closing
# brace at column 0. Handles bare `fn`, `pub fn` and `pub(super)`/`pub(crate)` spellings.
# Bash 3.2 compatible (no assoc arrays) — recomputed per call, the files are small.
fn_body() {
  awk -v fname="$1" '
    $0 ~ "^(pub(\\([a-z]+\\))? )?fn "fname"\\(" { inside=1 }
    inside { print }
    inside && /^\}/ { exit }
  ' $ROUTES_FILES
}

# require_row GROUP FULL_ROW_TEXT — the row asserting GROUP must exist VERBATIM: tier, build fn,
# body_limit and serves all pinned. The #[rustfmt::skip] guarantee makes the whole row one
# greppable line, so a one-token edit anywhere on it (a tier changed, a build fn pointed at
# another group's fn, a body limit nulled, a group mounted by a builder that never served it)
# fails here instead of passing green through a table that no longer says what it mounts.
require_row() {
  local group="$1" row="$2"
  grep -qF -- "$row" $ROUTES_FILES || {
    echo "audit-route-auth: FAIL — table row changed: no row matching: $row" >&2
    echo "  A row's tier, build fn, body limit and served-by set are its reviewed posture. If the" >&2
    echo "  change is intentional it must be reviewed and this assertion updated with routes/mod.rs." >&2
    fail=1
  }
}

require_row 'public_routes'              'Group { key: "public_routes", tier: Tier::Public, build: Documented(public_routes), body_limit: None, serves: Serves::AppOnly, preconditions: Preconditions::Exempt("by-design public: mounts no write method, so its own 405 is its answer"), anonymous: Anonymous::Public("liveness probe: published, unauthenticated by design"), rate_limit: None },'
require_row 'auth_only_routes'           'Group { key: "auth_only_routes", tier: Tier::HumanAuthOnly, build: Documented(auth_only_routes), body_limit: None, serves: Serves::AppOnly, preconditions: Preconditions::Refused, anonymous: Anonymous::Refused, rate_limit: None },'
require_row 'auth_only_status_routes'    'Group { key: "auth_only_status_routes", tier: Tier::AuthOnly, build: Documented(auth_only_status_routes), body_limit: None, serves: Serves::AppOnly, preconditions: Preconditions::Refused, anonymous: Anonymous::Refused, rate_limit: None },'
require_row 'gated_routes'               'Group { key: "gated_routes", tier: Tier::Gated, build: Documented(gated_routes), body_limit: None, serves: Serves::AppOnly, preconditions: Preconditions::Refused, anonymous: Anonymous::Refused, rate_limit: None },'
require_row 'admin_routes'               'Group { key: "admin_routes", tier: Tier::HumanGated, build: Documented(admin_routes), body_limit: None, serves: Serves::AppOnly, preconditions: Preconditions::Refused, anonymous: Anonymous::Refused, rate_limit: None },'
require_row 'blob_commit_routes'         'Group { key: "blob_commit_routes", tier: Tier::Gated, build: Documented(blob_commit_routes), body_limit: Some(BodyLimit::CommitDoor), serves: Serves::AppOnly, preconditions: Preconditions::Refused, anonymous: Anonymous::Refused, rate_limit: Some(PrincipalDoor::BlobWrite) },'
require_row 'blob_segment_routes'        'Group { key: "blob_segment_routes", tier: Tier::Gated, build: Documented(blob_segment_routes), body_limit: Some(BodyLimit::Fixed(blob_doors::BLOB_SEGMENT_MAX_BODY_BYTES)), serves: Serves::AppOnly, preconditions: Preconditions::Refused, anonymous: Anonymous::Refused, rate_limit: Some(PrincipalDoor::BlobWrite) },'
require_row 'blob_write_routes'          'Group { key: "blob_write_routes", tier: Tier::Gated, build: Documented(blob_write_routes), body_limit: None, serves: Serves::AppOnly, preconditions: Preconditions::Refused, anonymous: Anonymous::Refused, rate_limit: Some(PrincipalDoor::BlobWrite) },'
require_row 'shape_declare_routes'       'Group { key: "shape_declare_routes", tier: Tier::Gated, build: Documented(shape_declare_routes), body_limit: Some(BodyLimit::Fixed(gated::SHAPE_DECLARE_MAX_BODY_BYTES)), serves: Serves::AppOnly, preconditions: Preconditions::Refused, anonymous: Anonymous::Refused, rate_limit: None },'
require_row 'search_routes'            'Group { key: "search_routes", tier: Tier::Gated, build: Documented(search_routes), body_limit: None, serves: Serves::AppOnly, preconditions: Preconditions::Refused, anonymous: Anonymous::Refused, rate_limit: Some(PrincipalDoor::Search) },'
require_row 'query_routes'             'Group { key: "query_routes", tier: Tier::Gated, build: Documented(query_routes), body_limit: Some(BodyLimit::Fixed(QUERY_MAX_BODY_BYTES)), serves: Serves::AppOnly, preconditions: Preconditions::Refused, anonymous: Anonymous::Refused, rate_limit: Some(PrincipalDoor::Query) },'
require_row 'ingest_routes'            'Group { key: "ingest_routes", tier: Tier::Gated, build: Documented(ingest_routes), body_limit: None, serves: Serves::AppOnly, preconditions: Preconditions::Refused, anonymous: Anonymous::Refused, rate_limit: Some(PrincipalDoor::Ingest) },'
require_row 'graph_routes'             'Group { key: "graph_routes", tier: Tier::Gated, build: Documented(graph_routes), body_limit: None, serves: Serves::AppOnly, preconditions: Preconditions::Refused, anonymous: Anonymous::Refused, rate_limit: Some(PrincipalDoor::Graph) },'
require_row 'list_routes'              'Group { key: "list_routes", tier: Tier::Gated, build: Documented(list_routes), body_limit: None, serves: Serves::AppOnly, preconditions: Preconditions::Refused, anonymous: Anonymous::Refused, rate_limit: Some(PrincipalDoor::List) },'
require_row 'resource_write_routes'    'Group { key: "resource_write_routes", tier: Tier::Gated, build: Documented(resource_write_routes), body_limit: None, serves: Serves::AppOnly, preconditions: Preconditions::Refused, anonymous: Anonymous::Refused, rate_limit: Some(PrincipalDoor::ResourceWrite) },'
require_row 'internal_routes'            'Group { key: "internal_routes", tier: Tier::InternalHmac(SignatureKind::Reconcile), build: Undocumented(internal_routes), body_limit: None, serves: Serves::BothBuilders, preconditions: Preconditions::Refused, anonymous: Anonymous::Refused, rate_limit: None },'
require_row 'slack_link_internal_routes' 'Group { key: "slack_link_internal_routes", tier: Tier::InternalHmac(SignatureKind::SlackLink), build: Undocumented(slack_link_internal_routes), body_limit: None, serves: Serves::BothBuilders, preconditions: Preconditions::Refused, anonymous: Anonymous::Refused, rate_limit: None },'
require_row 'slack_mint_internal_routes' 'Group { key: "slack_mint_internal_routes", tier: Tier::InternalHmac(SignatureKind::SlackMint), build: Undocumented(slack_mint_internal_routes), body_limit: None, serves: Serves::BothBuilders, preconditions: Preconditions::Refused, anonymous: Anonymous::Refused, rate_limit: None },'
require_row 'slack_link_public_routes'   'Group { key: "slack_link_public_routes", tier: Tier::SelfGated, build: Undocumented(slack_link_public_routes), body_limit: None, serves: Serves::AppOnly, preconditions: Preconditions::Exempt("the IdP PKCE redirect target and its confirmation form: a browser navigation and a form post, neither a client write to a resource"), anonymous: Anonymous::Public("IdP redirect target: a browser arrives unauthenticated; the URL is registered with Slack"), rate_limit: None },'
require_row 'embed_internal_routes'      'Group { key: "embed_internal_routes", tier: Tier::CronSecret, build: Undocumented(embed_internal_routes), body_limit: None, serves: Serves::BothBuilders, preconditions: Preconditions::Exempt("Vercel crons: none is a client write to a resource, and the scheduler sends no precondition"), anonymous: Anonymous::Refused, rate_limit: None },'
require_row 'webhook_intake_routes'      'Group { key: "webhook_intake_routes", tier: Tier::BrokerAttested, build: Undocumented(webhook_intake_routes), body_limit: None, serves: Serves::AppOnly, preconditions: Preconditions::Refused, anonymous: Anonymous::Refused, rate_limit: None },'

# The unmatched path's posture, declared beside the table. A change to either builder's fallback, or
# to the refused prefixes, is a change of what an unauthenticated caller learns, so it is pinned
# like a row.
require_row 'FALLBACK'                   'const FALLBACK: Fallback = Fallback::LookupThenNotFound;'
require_row 'INTERNAL_FALLBACK'          'const INTERNAL_FALLBACK: Fallback = Fallback::Refused;'
require_row 'REFUSED_PREFIXES'           'const REFUSED_PREFIXES: &[&str] = &["/internal/"];'

# The precondition refusal's placement. It must be applied in mount_group, keyed on the row's
# designation and BEFORE apply_tier (so it is innermost, after every gate the tier applies), and
# never in apply_transport_layers, where it would run before authentication and answer an
# anonymous caller 400 instead of its 401.
MOUNT_BODY="$(fn_body mount_group)"
# The layer is applied in exactly one place in the routes module: the body of mount_group's
# `Preconditions::Refused` arm (cut at the next `Preconditions::` arm), before `apply_tier(`. One
# occurrence anywhere else (apply_transport_layers, a builder, an apply_tier arm, wrapped around
# apply_tier's result, or another designation's arm) puts it outside the gates or on the wrong
# groups. Comment lines are not code and are not counted.
LAYER_COUNT="$(cat $ROUTES_FILES | grep -v '^[[:space:]]*//' | grep -o 'refuse_unhonoured_preconditions' | wc -l | tr -d ' ')"
PRE_MOUNT="${MOUNT_BODY%%apply_tier(*}"
REFUSED_ARM="${PRE_MOUNT#*Preconditions::Refused =>}"
REFUSED_ARM="${REFUSED_ARM%%Preconditions::*}"
if [[ "$LAYER_COUNT" != "1" ]]; then
  echo "audit-route-auth: FAIL — precondition placement: refuse_unhonoured_preconditions is applied $LAYER_COUNT times in the routes module; exactly one, in mount_group's Refused arm" >&2
  echo "  Anywhere else (the transport, a builder, a tier arm, around apply_tier) it runs before a gate" >&2
  echo "  and answers an unauthenticated or refused caller 400 instead of its own answer." >&2
  fail=1
fi
if [[ "$PRE_MOUNT" != *"Preconditions::Refused =>"* || "$REFUSED_ARM" != *"refuse_unhonoured_preconditions"* ]]; then
  echo "audit-route-auth: FAIL — precondition placement: mount_group does not apply refuse_unhonoured_preconditions to Refused groups before apply_tier" >&2
  echo "  Added before the tier it is inside every gate: after require_auth, refuse_machine," >&2
  echo "  require_system_access and the signature gates; anywhere else it answers callers they refuse." >&2
  fail=1
fi

# The per-principal budget's placement. Like the precondition refusal it is applied in exactly one
# place, mount_group, keyed on the row's `rate_limit:` designation and BEFORE apply_tier, so it is
# inner to every gate: an unauthenticated or unapproved caller is refused by its gate and spends no
# budget. Applied anywhere else (the transport, a builder, a tier arm, around apply_tier) it would
# count callers the gates refuse, or bind to groups whose rows never chose it.
BUDGET_COUNT="$(cat $ROUTES_FILES | grep -v '^[[:space:]]*//' | grep -o 'require_principal_rate_limit' | wc -l | tr -d ' ')"
if [[ "$BUDGET_COUNT" != "1" ]]; then
  echo "audit-route-auth: FAIL — budget placement: require_principal_rate_limit is applied $BUDGET_COUNT times in the routes module; exactly one, in mount_group before apply_tier" >&2
  fail=1
fi
if [[ "$PRE_MOUNT" != *"match group.rate_limit"* || "$PRE_MOUNT" != *"require_principal_rate_limit"* ]]; then
  echo "audit-route-auth: FAIL — budget placement: mount_group does not apply require_principal_rate_limit from the row's rate_limit before apply_tier" >&2
  echo "  Added before the tier it is inner to every gate; after it, a refused caller spends the budget." >&2
  fail=1
fi

# The tier stacks: apply_tier is the one place a middleware stack is spelled. Every middleware
# name the postures promise must appear in its body — a name dropped here un-gates every group
# whose tier names it. (Bodies are captured and matched as strings, never piped to `grep -q`:
# under `set -o pipefail`, grep's early exit on match SIGPIPEs the producer mid-stream and turns
# a MATCH into a pipeline failure.)
TIER_BODY="$(fn_body apply_tier)"
assert_in_body() {
  local layer="$1"; shift
  [[ "$TIER_BODY" == *"$layer"* ]] || {
    echo "audit-route-auth: FAIL — missing auth wiring: '$layer' not applied by apply_tier in $ROUTES" >&2
    echo "  A tier's stack is applied exactly once; a middleware name missing from it serves every" >&2
    echo "  group of that tier unauthenticated (or unlimited, for the rate seam)." >&2
    fail=1
  }
}
assert_in_body 'auth::require_auth'
assert_in_body 'auth::refuse_machine'
assert_in_body 'require_system_access'
assert_in_body 'require_relay_trust'
assert_in_body 'require_route_rate_limit'
assert_in_body 'require_internal_signature'
assert_in_body 'require_slack_link_signature'
assert_in_body 'require_slack_mint_signature'
assert_in_body 'cron_secret::require_cron_secret'
assert_in_body 'broker_attested::require_broker_attestation'
# The body ceilings are security controls too: the gated router's 25 MB inheritance and the
# doors' inner limits. A name dropped here re-widens a streamed-body window silently.
assert_in_body 'DefaultBodyLimit::max(GATED_MAX_BODY_BYTES)'

# ORDER is load-bearing in apply_tier, not just presence: the arms add middlewares INNER first
# (last-added is outermost and runs first, per the module doc), so the byte offsets must be
# strictly increasing along each arm's addition order. A swapped pair changes which refusal an
# unauthenticated caller meets first — a behavior change presence-greps stay green through.
#
# Each pin is ANCHORED on its arm's label and BOUNDED by the next arm's label (END = the end of the
# function): the search runs only inside that slice. An anchor alone fixes where a search starts,
# not where it stops — a name missing from its own arm would be found in a later one, and the pin
# would pass over an arm that lost its gate. Several arms share names (`auth::require_auth` is in
# four), which is exactly when an unbounded search lies.
require_order() {
  local fn_name="$1" start="$2" end="$3"; shift 3
  fn_body "$fn_name" | awk -v fn="$fn_name" -v start="$start" -v stop="$end" -v names="$*" '
    BEGIN { n = split(names, arr, " ") }
    { body = body $0 "\n" }
    END {
      # No `next`/`continue` here: gawk fatally rejects `next` in an END action, and the
      # macOS awk that accepted it is not the awk CI runs.
      bad = 0
      s = index(body, start)
      if (s == 0) {
        print "audit-route-auth: FAIL — order pin: arm label \x27" start "\x27 not found in " fn "\x27s body" > "/dev/stderr"
        exit 1
      }
      arm = substr(body, s + length(start))
      if (stop != "END") {
        e = index(arm, stop)
        if (e == 0) {
          print "audit-route-auth: FAIL — order pin: end label \x27" stop "\x27 does not follow \x27" start "\x27 in " fn "\x27s body" > "/dev/stderr"
          exit 1
        }
        arm = substr(arm, 1, e - 1)
      }
      cursor = 1
      for (i = 1; i <= n; i++) {
        # Sequential search within the arm: each name must first occur AFTER the previous one.
        idx = index(substr(arm, cursor), arr[i])
        if (idx == 0) {
          print "audit-route-auth: FAIL — order pin: \x27" arr[i] "\x27 not found in " fn "\x27s \x27" start "\x27 arm (after offset " cursor-1 ")" > "/dev/stderr"
          bad = 1
        } else {
          cursor = cursor + idx - 1 + length(arr[i])
        }
      }
      exit bad
    }' || fail=1
}
require_order apply_tier 'Tier::AuthOnly =>' 'Tier::HumanAuthOnly =>' 'auth::require_auth'
require_order apply_tier 'Tier::HumanAuthOnly =>' 'Tier::Gated =>' 'auth::refuse_machine' 'auth::require_auth'
require_order apply_tier 'Tier::Gated =>' 'Tier::HumanGated =>' 'system_access::require_system_access' 'auth::require_auth' 'require_relay_trust' 'DefaultBodyLimit::max(GATED_MAX_BODY_BYTES)'
require_order apply_tier 'Tier::HumanGated =>' 'Tier::InternalHmac' 'system_access::require_system_access' 'auth::refuse_machine' 'auth::require_auth' 'require_relay_trust' 'DefaultBodyLimit::max(GATED_MAX_BODY_BYTES)'
require_order apply_tier 'Tier::InternalHmac' 'Tier::CronSecret =>' 'rate_limit::require_route_rate_limit' 'internal_auth::require_internal_signature'
require_order apply_tier 'Tier::CronSecret =>' 'Tier::BrokerAttested =>' 'cron_secret::require_cron_secret'
require_order apply_tier 'Tier::BrokerAttested =>' 'END' 'broker_attested::require_broker_attestation'

# Both builders must mount FROM the table. A builder that stops consuming it (e.g. re-derives its
# own router) is a second, drift-prone wiring path — the exact thing the table exists to prevent.
# The body is captured, not piped to `grep -q`, for the reason given at TIER_BODY above.
for app in $APP_BUILDERS; do
  [[ "$(fn_body "$app")" == *mount_group* ]] || {
    echo "audit-route-auth: FAIL — app builder '$app' does not mount from the route table" >&2
    echo "  Both builders must consume route_table() via mount_group; a builder assembling its" >&2
    echo "  own router is a parallel wiring path the posture assertions cannot see." >&2
    fail=1
  }
done

# (b1) Each budgeted door's handlers are mounted in its group and nowhere else, and each budgeted
#      group mounts exactly them. A door's budget binds through its row's `rate_limit:`, so a handler
#      moved back into gated_routes (or a second mount of it there) is served unbudgeted while the
#      operator's limit reads as live; a handler added to a budgeted group spends a budget nobody
#      chose for it. The blob write groups are pinned by (b1-blob) below.
read -r -d '' BUDGETED_DOORS <<'EOF3' || true
graph_routes	handlers::graph::atlas_home
graph_routes	handlers::graph::cogmap_neighborhood_slice
graph_routes	handlers::graph::cogmap_panorama
graph_routes	handlers::graph::context_composition
graph_routes	handlers::graph::context_panorama
graph_routes	handlers::graph::entry
graph_routes	handlers::graph::region_composition
graph_routes	handlers::graph::traverse
graph_routes	handlers::events::element_positions
graph_routes	handlers::events::element_trail
ingest_routes	handlers::ingest::create
ingest_routes	handlers::ingest::update
list_routes	handlers::resources::list
query_routes	handlers::query::query
resource_write_routes	handlers::meta::update_meta
resource_write_routes	handlers::resources::update
search_routes	handlers::search::search
EOF3
BUDGETED_GROUPS='search_routes|query_routes|ingest_routes|graph_routes|list_routes|resource_write_routes'
BUDGETED_NOW="$(printf '%s\n' "$ALL" | awk -F'\t' -v g="^($BUDGETED_GROUPS)$" '$1 ~ g' | sort -u)"
if [[ "$BUDGETED_NOW" != "$(printf '%s\n' "$BUDGETED_DOORS" | sort -u)" ]]; then
  echo "audit-route-auth: FAIL — the budgeted groups do not mount exactly the reviewed budgeted handlers:" >&2
  diff <(printf '%s\n' "$BUDGETED_DOORS" | sort -u) <(printf '%s\n' "$BUDGETED_NOW") >&2 || true
  echo "  A handler joins or leaves a per-principal budget only here and in its group, in review." >&2
  fail=1
fi
BUDGETED_HANDLERS="$(printf '%s\n' "$BUDGETED_DOORS" | cut -f2 | sort -u)"
ESCAPED="$(printf '%s\n' "$ALL" | awk -F'\t' -v g="^($BUDGETED_GROUPS)$" 'NR==FNR{h[$0]=1; next} $1 !~ g && ($2 in h) {print $1"\t"$2}' <(printf '%s\n' "$BUDGETED_HANDLERS") -)"
if [[ -n "$ESCAPED" ]]; then
  echo "audit-route-auth: FAIL — a budgeted handler is also mounted outside its budgeted group:" >&2
  printf '  %s\n' "$ESCAPED" >&2
  fail=1
fi

# (b1-graph) Every route under /api/graph/ is a graph read and spends the graph budget, so its
#      handler is mounted in graph_routes and in no other group. (b1) pins handlers by name; this
#      reads each handler's utoipa `path = "/api/graph/..."`, so a new graph route mounted in
#      another group fails here before anyone lists it.
GRAPH_PATH_HANDLERS="$(for f in "${HANDLERS_DIR:-crates/temper-api/src/handlers}"/*.rs; do
  awk -v mod="$(basename "$f" .rs)" '
    /path = "\/api\/graph\// { p = 1 }
    p && match($0, /pub async fn [A-Za-z0-9_]+\(/) {
      print "handlers::" mod "::" substr($0, RSTART + 13, RLENGTH - 14)
      p = 0
    }' "$f"
done | sort -u)"
if [[ -z "$GRAPH_PATH_HANDLERS" ]]; then
  echo "audit-route-auth: FAIL — no handler declares a path under /api/graph/ (or the handlers moved)" >&2
  fail=1
fi
OFF_GRAPH="$(printf '%s\n' "$ALL" | awk -F'\t' 'NR==FNR{h[$0]=1; next} $1 != "graph_routes" && ($2 in h) {print $1"\t"$2}' <(printf '%s\n' "$GRAPH_PATH_HANDLERS") -)"
if [[ -n "$OFF_GRAPH" ]]; then
  echo "audit-route-auth: FAIL — a route under /api/graph/ is mounted outside graph_routes, so it spends no graph budget:" >&2
  printf '  %s\n' "$OFF_GRAPH" >&2
  fail=1
fi

# (b1-blob) Every blob handler is either budgeted or reviewed as unbudgeted. The blob write doors spend
#      the per-principal blob-write budget, which binds to the three blob write groups through their
#      rows' `rate_limit:` designation. A blob handler mounted in any other group carries no budget,
#      so it must be one of the reviewed reads (or `relate`, one edge write with no provider I/O).
#      A new blob write door mounted outside the budgeted groups fails here until it is placed in
#      one, or reviewed onto the unbudgeted list.
BLOB_BUDGETED_GROUPS='blob_commit_routes|blob_segment_routes|blob_write_routes'
read -r -d '' BLOB_UNBUDGETED <<'EOF2' || true
handlers::blobs::get
handlers::blobs::list
handlers::blobs::relate
handlers::blobs::relations
handlers::blobs::upload_progress
EOF2
UNBUDGETED_BLOBS="$(printf '%s\n' "$ALL" | awk -F'\t' -v g="^($BLOB_BUDGETED_GROUPS)$" '$2 ~ /^handlers::blobs::/ && $1 !~ g {print $2}' | sort -u)"
UNREVIEWED_BLOBS="$(comm -23 <(printf '%s\n' "$UNBUDGETED_BLOBS" | sed '/^$/d') <(printf '%s\n' "$BLOB_UNBUDGETED" | sort -u))"
if [[ -n "$UNREVIEWED_BLOBS" ]]; then
  echo "audit-route-auth: FAIL — blob handler(s) mounted outside the budgeted blob groups and not reviewed as unbudgeted:" >&2
  printf '  %s\n' $UNREVIEWED_BLOBS >&2
  echo "  A blob write door belongs in blob_commit_routes, blob_segment_routes or blob_write_routes," >&2
  echo "  which spend the per-principal blob-write budget. A read is added to BLOB_UNBUDGETED here." >&2
  fail=1
fi
STRAY_IN_BUDGET="$(printf '%s\n' "$ALL" | awk -F'\t' -v g="^($BLOB_BUDGETED_GROUPS)$" '$1 ~ g && $2 !~ /^handlers::blobs::/ {print $1"\t"$2}')"
if [[ -n "$STRAY_IN_BUDGET" ]]; then
  echo "audit-route-auth: FAIL — a non-blob handler is mounted in a budgeted blob group:" >&2
  printf '  %s\n' "$STRAY_IN_BUDGET" >&2
  fail=1
fi

# (b2) The admin group is admin-ONLY by membership, not just by tier. Its tier is the gated stack,
# which admits any approved principal; what makes a route there admin-only is the handler minting
# the sealed `&SystemAdmin` proof (`require_system_admin`, or the erasure doors' 404-rendering
# `require_erasure_operator`) that its service then requires. A scoped handler (owner/maintainer/
# actor arms — the ledger, machine-client siblings, reblock) mounted here would be documented under
# the `Admin` tag as admin-only while admitting non-admins. This asserts PRESENCE of the mint in the
# handler's body; that the mint precedes any lookup is the service signature's job (the proof is a
# parameter, so nothing can run on the service side without it) plus review.
HANDLERS_DIR="${HANDLERS_DIR:-crates/temper-api/src/handlers}"
ADMIN_HANDLERS="$(printf '%s\n' "$ALL" | awk -F'\t' '$1=="admin_routes"{print $2}')"
if [[ -z "$ADMIN_HANDLERS" ]]; then
  echo "audit-route-auth: FAIL — admin_routes mounts no handlers (or the group was renamed)" >&2
  fail=1
fi
for h in $ADMIN_HANDLERS; do
  mod="$(printf '%s' "$h" | cut -d: -f3)"
  fname="$(printf '%s' "$h" | cut -d: -f5)"
  body="$(awk -v f="pub async fn ${fname}(" 'index($0,f){p=1} p{print} p&&/^}/{exit}' "${HANDLERS_DIR}/${mod}.rs" 2>/dev/null || true)"
  if [[ -z "$body" ]]; then
    echo "audit-route-auth: FAIL — admin_routes mounts $h but its body was not found in ${HANDLERS_DIR}/${mod}.rs" >&2
    fail=1
  elif [[ "$body" != *"require_system_admin("* && "$body" != *"require_erasure_operator("* ]]; then
    echo "audit-route-auth: FAIL — admin_routes mounts $h, which does not mint the &SystemAdmin proof" >&2
    echo "  Every route in routes/admin.rs must be admin-only: its handler mints the proof via" >&2
    echo "  require_system_admin (or require_erasure_operator). A scoped handler belongs in gated_routes." >&2
    fail=1
  fi
done

# (c) The review-required route set must match the reviewed baseline.
NORM_BASELINE="$(printf '%s\n' "$BASELINE" | sort -u)"
if [[ "${UPDATE_BASELINE:-}" == "1" ]]; then
  printf '%s\n' "$REVIEW_CURRENT"
  echo "^^^ copy into BASELINE after confirming each route is intentionally unauthenticated and self-gates." >&2
  exit 0
fi
if ! diff <(printf '%s\n' "$NORM_BASELINE") <(printf '%s\n' "$REVIEW_CURRENT") >/tmp/route-auth.diff 2>&1; then
  echo "audit-route-auth: FAIL — the set of unauthenticated/self-gated/signature routes changed." >&2
  echo "A route NOT behind require_auth must carry its own compensating control (secret, signature, PKCE)." >&2
  echo "diff (baseline -> current):" >&2
  cat /tmp/route-auth.diff >&2
  echo "If reviewed and correct: UPDATE_BASELINE=1 .github/scripts/audit-route-auth.sh" >&2
  fail=1
fi

# (d) The gated→auth_only widening boundary: a handler ADDED to auth_only fails until
# acknowledged — the one auth-covered group a silent move into drops the system-access gate.
AUTH_ONLY_CURRENT="$(printf '%s\n' "$ALL" | grep -E '^auth_only_routes'$'\t' || true)"
NORM_AUTH_ONLY="$(printf '%s\n' "$AUTH_ONLY_BASELINE" | sort -u)"
if ! diff <(printf '%s\n' "$NORM_AUTH_ONLY") <(printf '%s\n' "$AUTH_ONLY_CURRENT") >/tmp/route-auth-authonly.diff 2>&1; then
  echo "audit-route-auth: FAIL — the auth_only group's handler set changed." >&2
  echo "A handler moved INTO auth_only from a gated group drops require_system_access while keeping" >&2
  echo "JWT auth — a privilege widening. diff (baseline -> current):" >&2
  cat /tmp/route-auth-authonly.diff >&2
  echo "If reviewed and correct: extend AUTH_ONLY_BASELINE in this script." >&2
  fail=1
fi

# (d2) The machine-admitting self-service group is pinned to its one handler. Its tier is plain
# AuthOnly — no system-access gate and no machine refusal — so a handler added here is a door an
# unapproved machine walks through.
AUTH_ONLY_STATUS_CURRENT="$(printf '%s\n' "$ALL" | grep -E '^auth_only_status_routes'$'\t' || true)"
NORM_AUTH_ONLY_STATUS="$(printf '%s\n' "$AUTH_ONLY_STATUS_BASELINE" | sort -u)"
if [[ "$NORM_AUTH_ONLY_STATUS" != "$AUTH_ONLY_STATUS_CURRENT" ]]; then
  echo "audit-route-auth: FAIL — the auth_only_status group's handler set changed." >&2
  echo "  It is the one self-service group a machine reaches with no system-access gate; it carries" >&2
  echo "  the profile read and nothing else. baseline -> current:" >&2
  diff <(printf '%s\n' "$NORM_AUTH_ONLY_STATUS") <(printf '%s\n' "$AUTH_ONLY_STATUS_CURRENT") >&2 || true
  echo "  If reviewed and correct: extend AUTH_ONLY_STATUS_BASELINE in this script." >&2
  fail=1
fi

AUTH_COVERED_HANDLERS="$(printf '%s\n' "$ALL" | grep -E "^($AUTH_COVERED)"$'\t' | cut -f2 | sort -u)"

# One row per auth-covered handler `handlers::<mod>::<fn>`, read from its signature: from
# `pub async fn <fn>(` in handlers/<mod>.rs through the line that opens its body. Columns: the
# handler; how many identity extractors the signature names (`: AuthUser`, a person, or
# `: AnyPrincipal`, the opt-in that admits a machine), counted as `grep -o` counts them; and 1 when
# it takes AnyPrincipal. A handler whose signature is not found reads `-` in both columns. Checks
# (e) and (f) both read this table. It is built in one awk process rather than a pipeline per
# handler per check, because test-audit-route-auth.sh runs this whole auditor once per fixture.
SIGNATURE_TABLE="$(printf '%s\n' "$AUTH_COVERED_HANDLERS" | awk -F'::' -v dir="$HANDLERS_DIR" '
  NF == 0 { next }
  NF != 3 { print $0 "\t-\t-"; next }
  {
    file = dir "/" $2 ".rs"; f = "pub async fn " $3 "("
    p = 0; found = 0; n = 0; any = 0
    while ((getline line < file) > 0) {
      if (index(line, f)) p = 1
      if (!p) continue
      found = 1
      s = line
      while (match(s, /:[[:space:]]*(AuthUser|AnyPrincipal)([^A-Za-z0-9_]|$)/)) { n++; s = substr(s, RSTART + RLENGTH) }
      if (line ~ /:[[:space:]]*AnyPrincipal([^A-Za-z0-9_]|$)/) any = 1
      if (line ~ /\{[[:space:]]*$/) break
    }
    close(file)
    if (found) print $0 "\t" n "\t" any; else print $0 "\t-\t-"
  }')"

# (e) Every auth-covered handler names exactly one identity extractor. The extractor is where WHO
# is decided: `AuthUser` refuses a machine, `AnyPrincipal` admits one. A handler naming neither
# reads no identity and so refuses nobody — on a machine-admitting tier, a refused act served to a
# machine. A handler naming both has two answers to one question. The no-extractor baseline is
# empty: every authenticated handler today names one.
read -r -d '' NO_EXTRACTOR_BASELINE <<'EOF' || true
EOF
NO_EXTRACTOR_CURRENT=""
while IFS=$'\t' read -r h n _; do
  [[ -n "$h" ]] || continue
  if [[ "$n" == "-" ]]; then
    echo "audit-route-auth: FAIL — auth-covered handler $h: signature not found under ${HANDLERS_DIR}" >&2
    fail=1
    continue
  fi
  if [[ "$n" == "0" ]]; then
    NO_EXTRACTOR_CURRENT="${NO_EXTRACTOR_CURRENT}${h}"$'\n'
  elif [[ "$n" != "1" ]]; then
    echo "audit-route-auth: FAIL — auth-covered handler $h names $n identity extractors; exactly one" >&2
    echo "  (AuthUser for a person's act, AnyPrincipal for content and workflow) decides who it admits." >&2
    fail=1
  fi
done <<< "$SIGNATURE_TABLE"
NORM_NO_EXTRACTOR="$(printf '%s\n' "$NO_EXTRACTOR_BASELINE" | grep . | sort -u || true)"
NO_EXTRACTOR_CURRENT="$(printf '%s' "$NO_EXTRACTOR_CURRENT" | grep . | sort -u || true)"
if [[ "$NORM_NO_EXTRACTOR" != "$NO_EXTRACTOR_CURRENT" ]]; then
  echo "audit-route-auth: FAIL — an auth-covered handler names no identity extractor:" >&2
  diff <(printf '%s\n' "$NORM_NO_EXTRACTOR") <(printf '%s\n' "$NO_EXTRACTOR_CURRENT") >&2 || true
  echo "  Take AuthUser (a person's act; refuses a machine) or AnyPrincipal (content and workflow;" >&2
  echo "  admits a machine) — a handler that reads no identity refuses no one." >&2
  fail=1
fi

# (f) The machine-admitting handlers are pinned. `AnyPrincipal` is the opt-in that lets a machine
# reach a handler, so the set of handlers taking it is the machine surface. A new one fails until
# this baseline is edited, and that edit is the explicit statement that the act is content or
# workflow.
read -r -d '' ANY_PRINCIPAL_BASELINE <<'EOF' || true
handlers::auditor::complete
handlers::auditor::dispatch
handlers::auditor::sweep
handlers::blobs::append_segment
handlers::blobs::begin_upload
handlers::blobs::commit
handlers::blobs::delete
handlers::blobs::finalize_upload
handlers::blobs::get
handlers::blobs::list
handlers::blobs::relate
handlers::blobs::relations
handlers::blobs::upload_progress
handlers::citation_audits::list
handlers::citation_audits::record
handlers::citation_audits::record_for_block
handlers::cognitive_maps::analytics
handlers::cognitive_maps::genesis
handlers::cognitive_maps::list
handlers::cognitive_maps::materialize
handlers::cognitive_maps::materialize_delta
handlers::cognitive_maps::reconcile
handlers::cognitive_maps::region_metrics
handlers::cognitive_maps::shape
handlers::cognitive_maps::show
handlers::contexts::analytics
handlers::contexts::create
handlers::contexts::delete
handlers::contexts::get
handlers::contexts::list
handlers::contexts::materialize
handlers::contexts::materialize_delta
handlers::contexts::region_metrics
handlers::contexts::rename
handlers::contexts::resolve
handlers::contexts::restore
handlers::contexts::shape
handlers::data_artifact_shapes::declare_cogmap_shape
handlers::data_artifact_shapes::declare_shape
handlers::data_artifact_shapes::get_shape
handlers::data_artifact_shapes::list_cogmap_shapes
handlers::data_artifact_shapes::list_shapes
handlers::data_artifacts::ask
handlers::data_artifacts::commit
handlers::data_artifacts::get
handlers::data_artifacts::get_by_id
handlers::data_artifacts::list
handlers::edges::assert
handlers::edges::fold
handlers::edges::lineage
handlers::edges::list
handlers::edges::list_connections
handlers::edges::retype
handlers::edges::reweight
handlers::events::changes
handlers::events::cursor
handlers::events::element_positions
handlers::events::element_trail
handlers::evidence::evidence
handlers::facets::list_edge_facets
handlers::facets::list_resource_facets
handlers::facets::retract_edge_facet
handlers::facets::set_edge_facet
handlers::facets::set_facet
handlers::graph::atlas_home
handlers::graph::cogmap_neighborhood_slice
handlers::graph::cogmap_panorama
handlers::graph::context_composition
handlers::graph::context_panorama
handlers::graph::entry
handlers::graph::region_composition
handlers::graph::traverse
handlers::ingest::create
handlers::ingest::update
handlers::invocations::close
handlers::invocations::list
handlers::invocations::open
handlers::invocations::show
handlers::me::context_activity
handlers::meta::get_meta
handlers::meta::update_meta
handlers::profiles::get
handlers::query::query
handlers::reblock::reblock
handlers::resources::annotate
handlers::resources::create
handlers::resources::delete
handlers::resources::get
handlers::resources::get_content
handlers::resources::list
handlers::resources::provenance
handlers::resources::read_block
handlers::resources::update
handlers::schema::describe_doc_type
handlers::schema::describe_open_meta
handlers::schema::list_doc_types
handlers::search::search
handlers::segments::append_block_handler
handlers::segments::finalize_handler
handlers::segments::list_blocks_handler
handlers::steward::advance
handlers::steward::candidates
handlers::steward::delta
handlers::steward::dispatch
handlers::steward::sweep
handlers::teams::detail
handlers::teams::list
EOF
ANY_PRINCIPAL_CURRENT=""
while IFS=$'\t' read -r h _ any; do
  if [[ "$any" == "1" ]]; then
    ANY_PRINCIPAL_CURRENT="${ANY_PRINCIPAL_CURRENT}${h}"$'\n'
  fi
done <<< "$SIGNATURE_TABLE"
ANY_PRINCIPAL_CURRENT="$(printf '%s' "$ANY_PRINCIPAL_CURRENT" | grep . | sort -u || true)"
NORM_ANY_PRINCIPAL="$(printf '%s\n' "$ANY_PRINCIPAL_BASELINE" | grep . | sort -u || true)"
if [[ "${1:-}" == "--list-any-principal" ]]; then
  printf '%s\n' "$ANY_PRINCIPAL_CURRENT"
  exit 0
fi
if [[ "$NORM_ANY_PRINCIPAL" != "$ANY_PRINCIPAL_CURRENT" ]]; then
  echo "audit-route-auth: FAIL — the set of machine-admitting (AnyPrincipal) handlers changed." >&2
  echo "  A machine reaches only content and workflow. baseline -> current:" >&2
  diff <(printf '%s\n' "$NORM_ANY_PRINCIPAL") <(printf '%s\n' "$ANY_PRINCIPAL_CURRENT") >&2 || true
  echo "  If the act is content or workflow: extend ANY_PRINCIPAL_BASELINE in this script" >&2
  echo "  (.github/scripts/audit-route-auth.sh --list-any-principal prints the current set)." >&2
  fail=1
fi

# (g) No raw proof outside the middleware. The compiler is the gate — the planted extension is a
# type private to `middleware/`, which nothing else can name — and this is its backstop: reading
# the classified caller, an unclassified profile, or the planted newtype out of request extensions
# anywhere else would bypass the extractors (e) and (f) pin. Each file is flattened to one line
# first, so a call split across lines (`.extensions()` / `.get::<…>()`) is still one match, and a
# path-qualified type (`super::Planted`, `temper_services::auth::Caller`) is matched too.
API_SRC_DIR="${API_SRC_DIR:-crates/temper-api/src}"
RAW_PROOF_TYPES='([A-Za-z_][A-Za-z0-9_]*::)*(Caller|AuthenticatedProfile|Planted)([^A-Za-z0-9_]|$)'
RAW_PROOF_RE="extensions[[:space:]]*(\(\))?[[:space:]]*\.[[:space:]]*(get|get_mut|remove|insert)[[:space:]]*::[[:space:]]*<[[:space:]]*${RAW_PROOF_TYPES}|Extension[[:space:]]*<[[:space:]]*${RAW_PROOF_TYPES}"
if [[ ! -d "$API_SRC_DIR/middleware" ]]; then
  echo "audit-route-auth: FAIL — raw-proof check: ${API_SRC_DIR}/middleware not found (moved?)" >&2
  fail=1
fi
RAW_PROOF_HITS=""
while IFS= read -r f; do
  if tr '\n' ' ' < "$f" | grep -Eq "$RAW_PROOF_RE"; then
    RAW_PROOF_HITS="${RAW_PROOF_HITS}${f}"$'\n'
  fi
done < <(find "$API_SRC_DIR" -name '*.rs' -not -path "$API_SRC_DIR/middleware/*" | sort)
if [[ -n "$RAW_PROOF_HITS" ]]; then
  echo "audit-route-auth: FAIL — a raw caller proof read from request extensions outside middleware/:" >&2
  printf '  %s\n' $RAW_PROOF_HITS >&2
  echo "  Take the identity through AuthUser or AnyPrincipal; they are the only reads of the caller." >&2
  fail=1
fi

# (h) Every route in an auth-covered group is mounted by its handler's path. Checks (d) through (f)
# find a group's handlers by the text `handlers::<mod>::<fn>`, and the refusal table finds its
# operations through the OpenAPI document; a route mounted any other way — an aliased import
# (`use crate::handlers::teams as t`), a closure, a function local to the routes file, a raw
# `.route(` with no OpenAPI entry — is invisible to all of them. So in each file that defines an
# auth-covered group (outside its test module): every `.routes(` argument is a `routes!(` whose
# arguments are each `handlers::<mod>::<fn>`, `handlers` and the `routes!` macro are imported only
# plainly, nothing mounts through `.route(`/`.nest(`/`.fallback(`, and a `.merge(` takes only another
# auth-covered group.
GROUP_FILES=""
# The route scan reads routes/*.rs only; a module nested beneath it would be read by nothing.
if [ -d "$ROUTES" ]; then
  NESTED="$(find "$ROUTES" -mindepth 2 -name '*.rs' | sort)"
  if [[ -n "$NESTED" ]]; then
    echo "audit-route-auth: FAIL — a Rust file nested under the routes module, which no check reads:" >&2
    printf '  %s\n' $NESTED >&2
    fail=1
  fi
fi
for f in $ROUTES_FILES; do
  if grep -Eq "fn (${AUTH_COVERED})\(" "$f"; then GROUP_FILES="${GROUP_FILES} ${f}"; fi
done
UNNAMED_MOUNTS=""
for f in $GROUP_FILES; do
  # The file's source with comments and test modules removed, flattened so a multi-line `routes!(`
  # or `use` is one match. Comments go first — `//` and `/* */`, but never inside a string literal,
  # so a URL in a string cannot cut off the code after it. Then each test module is skipped and the
  # scan resumes after it: a `#[cfg(test)]` line whose next item is `mod x;` drops that one line,
  # and `mod x {` drops through its matching close brace (braces counted outside strings). A
  # test-only `use` or item ends nothing, and no test module, wherever it sits, hides what follows.
  body="$(awk '
    # Lexer state persists across lines: a block comment, an ordinary string (which may span
    # lines) or a raw string `r#"…"#` (closed by a quote and the same number of hashes, held in
    # `rawend`). Char literals are passed whole, so a quote or slash char cannot flip that state.
    function strip(line,    out, i, n, c, d, h) {
      out = ""; n = length(line)
      for (i = 1; i <= n; i++) {
        c = substr(line, i, 1); d = substr(line, i + 1, 1)
        if (inblk) { if (c == "*" && d == "/") { inblk = 0; i++ } ; continue }
        if (rawend != "") {
          if (substr(line, i, length(rawend)) == rawend) { out = out rawend; i += length(rawend) - 1; rawend = "" }
          else out = out c
          continue
        }
        if (inq) { out = out c; if (c == "\\") { out = out d; i++ } else if (c == "\"") inq = 0; continue }
        if (c == "r" && (d == "\"" || d == "#") && (i == 1 || substr(line, i - 1, 1) !~ /[A-Za-z0-9_]/)) {
          h = ""; while (substr(line, i + 1 + length(h), 1) == "#") h = h "#"
          if (substr(line, i + 1 + length(h), 1) == "\"") {
            out = out "r" h "\""; i += 1 + length(h); rawend = "\"" h
            continue
          }
        }
        if (c == "'"'"'" && substr(line, i + 2, 1) == "'"'"'") { out = out substr(line, i, 3); i += 2; continue }
        if (c == "'"'"'" && d == "\\" && substr(line, i + 3, 1) == "'"'"'") { out = out substr(line, i, 4); i += 3; continue }
        if (c == "\"") { inq = 1; out = out c; continue }
        if (c == "/" && d == "/") break
        if (c == "/" && d == "*") { inblk = 1; i++; continue }
        out = out c
      }
      return out
    }
    # Net braces on a line, ignoring those inside string and char literals.
    function braces(line,    t, o, cl) {
      t = line; gsub(/"([^"\\]|\\.)*"/, "", t); gsub(/'"'"'(\\.|[^'"'"'\\])'"'"'/, "", t)
      o = gsub(/\{/, "{", t); cl = gsub(/\}/, "}", t)
      return o - cl
    }
    { line = strip($0) }
    skipping {
      depth += braces(line)
      if (depth <= 0) skipping = 0
      next
    }
    pending && line ~ /^[[:space:]]*$/ { next }
    pending && line ~ /^[[:space:]]*(pub(\([a-z]+\))?[[:space:]]+)?mod[[:space:]]/ {
      pending = 0
      if (line ~ /;[[:space:]]*$/) next
      depth = braces(line); skipping = (depth > 0)
      next
    }
    pending { pending = 0; print held }
    line ~ /^[[:space:]]*#\[cfg\(test\)\][[:space:]]*$/ { pending = 1; held = line; next }
    { print line }
    END { if (inblk || inq || rawend != "") print "@@UNTERMINATED@@" }
  ' "$f" | tr '\n' ' ')"
  # A comment or string still open at the end of the file means the lexer lost its place, and
  # everything after that point was read as one comment or string: fail closed.
  if printf '%s' "$body" | grep -qF '@@UNTERMINATED@@'; then
    UNNAMED_MOUNTS="${UNNAMED_MOUNTS}${f}: a comment or string the scan could not close (it read nothing after it)"$'\n'
  fi
  # The scan must still hold every group the file defines; a body that lost one read nothing of it.
  for g in $(grep -Eo "fn (${AUTH_COVERED})\(" "$f" | sed -E 's/^fn //; s/\($//' | sort -u); do
    if ! printf '%s' "$body" | grep -Eq "fn ${g}\("; then
      UNNAMED_MOUNTS="${UNNAMED_MOUNTS}${f}: ${g} is not in the scanned source (a test-module skip swallowed it)"$'\n'
    fi
  done
  while IFS= read -r arg; do
    [[ -z "$arg" ]] && continue
    if ! [[ "$arg" =~ ^handlers::[a-z_0-9]+::[a-z_0-9]+$ ]]; then
      UNNAMED_MOUNTS="${UNNAMED_MOUNTS}${f}: routes!(${arg})"$'\n'
    fi
  done < <(printf '%s' "$body" | grep -Eo 'routes!\([^)]*\)' | sed -E 's/^routes!\(//; s/\)$//' | tr ',' '\n' | sed -E 's/^[[:space:]]+//; s/[[:space:]]+$//')
  while IFS= read -r r; do
    [[ -z "$r" ]] && continue
    UNNAMED_MOUNTS="${UNNAMED_MOUNTS}${f}: ${r} (a .routes( argument that is not routes!(...))"$'\n'
  done < <(printf '%s' "$body" | grep -Eo '\.routes[[:space:]]*\([[:space:]]*[^[:space:]]{1,40}' | grep -Ev '\.routes[[:space:]]*\([[:space:]]*routes!\(' || true)
  for hit in $(printf '%s' "$body" | { grep -Eo '(\.|::)(route|route_service|nest|nest_service|fallback|fallback_service|merge|routes)[[:space:]]*\(|Router::(route|route_service|nest|nest_service|fallback|fallback_service|merge|routes)([^A-Za-z0-9_!(]|$)' || true; } | grep -Ev '^\.(merge|routes)' | tr -d ' (' || true); do
    UNNAMED_MOUNTS="${UNNAMED_MOUNTS}${f}: ${hit}("$'\n'
  done
  while IFS= read -r m; do
    [[ -z "$m" ]] && continue
    if ! [[ "$m" =~ ^\.merge\([[:space:]]*(super::[a-z_]+::)?([a-z_]+_routes)\(\)[[:space:]]*\)$ ]] \
       || ! [[ "${BASH_REMATCH[2]}" =~ ^(${AUTH_COVERED})$ ]]; then
      UNNAMED_MOUNTS="${UNNAMED_MOUNTS}${f}: ${m}"$'\n'
    fi
  done < <(printf '%s' "$body" | grep -Eo '\.merge[[:space:]]*\([^)]*\)[[:space:]]*\)?' || true)
  while IFS= read -r u; do
    [[ -z "$u" ]] && continue
    if [[ "$u" != "use crate::handlers;" ]]; then
      UNNAMED_MOUNTS="${UNNAMED_MOUNTS}${f}: ${u}"$'\n'
    fi
  done < <(printf '%s' "$body" | grep -Eo '(^|[^A-Za-z0-9_])use [^;]*;' | sed -E 's/^[^u]*use /use /; s/[[:space:]]+/ /g' | grep -Ew 'handlers' || true)
  while IFS= read -r u; do
    [[ -z "$u" ]] && continue
    if [[ "$u" != "use utoipa_axum::routes;" ]]; then
      UNNAMED_MOUNTS="${UNNAMED_MOUNTS}${f}: ${u}"$'\n'
    fi
  done < <(printf '%s' "$body" | grep -Eo '(^|[^A-Za-z0-9_])use [^;]*;' | sed -E 's/^[^u]*use /use /; s/[[:space:]]+/ /g' | grep -Ew 'routes' || true)
done
if [[ -n "$UNNAMED_MOUNTS" ]]; then
  echo "audit-route-auth: FAIL — an auth-covered group mounts a route not named handlers::<mod>::<fn>:" >&2
  printf '%s' "$UNNAMED_MOUNTS" | sed 's/^/  /' >&2
  echo "  Mount it as routes!(handlers::<mod>::<fn>) under \`use crate::handlers;\`, so the extractor" >&2
  echo "  checks and the refusal table can see who it admits." >&2
  fail=1
fi

# (e2) An identity extractor is named by its own name. A renaming import (`AnyPrincipal as AuthUser`)
# or a type alias (`type AuthUser = AnyPrincipal;`) outside middleware/ would make (e) and (f) read
# one extractor as the other.
ALIASED="$(grep -REn '(AuthUser|AnyPrincipal)[[:space:]]+as[[:space:]]|as[[:space:]]+(AuthUser|AnyPrincipal)([^A-Za-z0-9_]|$)|type[[:space:]]+(AuthUser|AnyPrincipal)([^A-Za-z0-9_]|$)' "$API_SRC_DIR" --include='*.rs' | grep -v '^[^:]*/middleware/' || true)"
if [[ -n "$ALIASED" ]]; then
  echo "audit-route-auth: FAIL — an identity extractor imported under another name:" >&2
  printf '%s\n' "$ALIASED" | sed 's/^/  /' >&2
  fail=1
fi

# (i) The cron and intake handlers check nothing themselves: their gate is the tier layer of the
# one group that mounts them. Mounted from anywhere else, a handler would be served under that
# place's gate, or none. So, outside the two files that mount them (whole-line comments aside):
#   - no file under the API source names one of their `handlers::<mod>::<fn>` paths;
#   - every routes file imports the handlers module only as `use crate::handlers;` (an alias, a
#     brace or glob import, or a `handlers::<mod>` import would name a handler without its path);
#   - the handlers module re-exports none of them (`pub use <mod>::<fn>` would give one a new path).
# Fails closed if either mounting file is missing or names no handler.
API_SRC_DIR_I="${API_SRC_DIR:-crates/temper-api/src}"
for gated in embed_internal.rs webhook_intake.rs; do
  if [[ ! -f "$ROUTES/$gated" ]]; then
    echo "audit-route-auth: FAIL — $ROUTES/$gated (a tier-gated group's routes) is missing" >&2
    fail=1
    continue
  fi
  HANDLERS="$(grep -Eo 'handlers::[a-z0-9_]+::[a-z0-9_]+' "$ROUTES/$gated" | sort -u)"
  if [[ -z "$HANDLERS" ]]; then
    echo "audit-route-auth: FAIL — $ROUTES/$gated names no handler; the placement check read nothing" >&2
    fail=1
    continue
  fi
  for handler in $HANDLERS; do
    ELSEWHERE="$(grep -rlE --include='*.rs' "^[^/]*${handler}([^A-Za-z0-9_]|$)" "$API_SRC_DIR_I" "$ROUTES" 2>/dev/null \
      | grep -v "/routes/$gated\$" | grep -v "^$ROUTES/$gated\$" | sort -u || true)"
    if [[ -n "$ELSEWHERE" ]]; then
      echo "audit-route-auth: FAIL — $handler (gated by $gated's tier) is also named in: $ELSEWHERE" >&2
      fail=1
    fi
    mod="${handler#handlers::}"; fn_name="${mod#*::}"; mod="${mod%%::*}"
    REEXPORT="$(grep -rlE --include='mod.rs' "pub[[:space:]]+use[^;]*\\b${mod}::(\\{[^}]*\\b)?${fn_name}\\b" "$API_SRC_DIR_I/handlers" 2>/dev/null || true)"
    if [[ -n "$REEXPORT" ]]; then
      echo "audit-route-auth: FAIL — $handler is re-exported under another path in: $REEXPORT" >&2
      fail=1
    fi
  done
done
for f in "$ROUTES"/*.rs; do
  # Each `use` statement, flattened, that mentions the handlers module.
  IMPORTS="$(grep -v '^[[:space:]]*//' "$f" | tr '\n' ' ' | grep -Eo 'use[[:space:]][^;]*handlers[^;]*;' || true)"
  while IFS= read -r imp; do
    [[ -z "$imp" ]] && continue
    if [[ "$(printf '%s' "$imp" | tr -s '[:space:]' ' ')" != "use crate::handlers;" ]]; then
      echo "audit-route-auth: FAIL — $f imports handlers other than plainly: $imp" >&2
      fail=1
    fi
  done <<< "$IMPORTS"
done

if [[ "$fail" == "0" ]]; then
  echo "audit-route-auth: OK — $(printf '%s\n' "$REVIEW_CURRENT" | grep -c .) reviewed unauth routes; $(printf '%s\n' "$ALL" | grep -Ec "^($AUTH_COVERED)"$'\t') auth-covered; table rows and wiring present."
fi
exit "$fail"
