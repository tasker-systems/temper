#!/usr/bin/env bash
# .github/scripts/test-audit-route-auth.sh
#
# Test harness for audit-route-auth.sh's (b) TABLE/WIRING assertions. Runs the auditor against the
# real routes module and against fixture copies DERIVED from it by one targeted mutation each,
# asserting the auditor fails and names the reason.
#
# WHY A HARNESS RATHER THAN A COMMENT
# -----------------------------------
# The wiring assertion must be able to fail. It used to be a whole-file `grep -q` per layer name;
# every signature gate was mounted TWICE (create_app AND create_internal_app), so deleting one
# mount left the name present and the auditor GREEN while one deployed surface served the group
# ungated. The route table moved the surface again: both builders now consume ONE table through
# ONE apply_tier, so the possible regressions are a middleware lost from a TIER STACK, a row's
# TIER quietly changed, or a builder STOPPING CONSUMING the table. The fixtures below perform
# exactly those mutations on copies of the module and assert the auditor CAN fail, with the right
# message, on every CI run.
#
# Fixtures are derived from the live module rather than hand-written, so they cannot rot into
# testing a shape the code no longer has.
#
#   bash .github/scripts/test-audit-route-auth.sh

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
AUDIT_SCRIPT="${SCRIPT_DIR}/audit-route-auth.sh"
REPO_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"
REAL_ROUTES="${REPO_ROOT}/crates/temper-api/src/routes"
REAL_API_SRC="${REPO_ROOT}/crates/temper-api/src"
PASS=0
FAIL=0

FIXTURE_DIR="$(mktemp -d)"
trap 'rm -rf "$FIXTURE_DIR"' EXIT

# run_test NAME ROUTES_PATH EXPECTED_EXIT [EXPECTED_SUBSTRING]
#
# A fixture never matches the reviewed route BASELINE, so exit code alone cannot distinguish "the
# wiring assertion bit" from "the baseline diff tripped". EXPECTED_SUBSTRING pins the actual reason.
run_test() {
    local test_name="$1"
    local routes_path="$2"
    local expected_exit="$3"
    local expected_substr="${4:-}"

    local output actual_exit
    set +e
    # FIX_HANDLERS_DIR / FIX_API_SRC_DIR point the handler checks (e)/(f) and the source check (g)
    # at fixture copies; unset, the auditor reads the live tree.
    output="$(ROUTES_FILE="$routes_path" \
        HANDLERS_DIR="${FIX_HANDLERS_DIR:-${REPO_ROOT}/crates/temper-api/src/handlers}" \
        API_SRC_DIR="${FIX_API_SRC_DIR:-${REPO_ROOT}/crates/temper-api/src}" \
        bash "$AUDIT_SCRIPT" 2>&1)"
    actual_exit=$?
    set -e

    if [ "$actual_exit" -ne "$expected_exit" ]; then
        echo "  FAIL: ${test_name}"
        echo "    expected exit=${expected_exit} actual exit=${actual_exit}"
        echo "    output: ${output}"
        FAIL=$((FAIL + 1))
        return
    fi
    # Matched as a string, not piped to `grep -qF`. Under `pipefail`, grep's exit on the first
    # matching line can kill a printf still writing with SIGPIPE, and the pipeline then reports a
    # present message as missing.
    if [ -n "$expected_substr" ] && [[ "$output" != *"$expected_substr"* ]]; then
        echo "  FAIL: ${test_name}"
        echo "    exit code matched but expected message not found: ${expected_substr}"
        echo "    output: ${output}"
        FAIL=$((FAIL + 1))
        return
    fi
    echo "  PASS: ${test_name}"
    PASS=$((PASS + 1))
}

# copy_module OUTDIR — a fresh copy of the live routes module to mutate.
copy_module() {
    cp -R "$REAL_ROUTES" "$1"
}

echo "Running audit-route-auth.sh table/wiring tests..."
echo ""

# --- (a) the real routes module passes: every row present with its tier, every stack complete ---
run_test "real routes module: passes" "$REAL_ROUTES" 0

# --- (b) a middleware dropped from a tier stack must fail, naming the middleware ---
# The gated tier losing require_auth: every gated group on BOTH builders would authenticate nobody.
FIX="${FIXTURE_DIR}/no_require_auth"
copy_module "$FIX"
python3 - "$FIX/mod.rs" <<'PYEOF'
import sys
p = sys.argv[1]
lines = [l for l in open(p).readlines() if "auth::require_auth" not in l]
open(p, "w").writelines(lines)
PYEOF
run_test "require_auth dropped from apply_tier: fails" "$FIX" 1 \
    "'auth::require_auth' not applied by apply_tier"

# The reconcile signature lost: internal_routes serves its HMAC group ungated.
FIX="${FIXTURE_DIR}/no_internal_signature"
copy_module "$FIX"
python3 - "$FIX/mod.rs" <<'PYEOF'
import sys
p = sys.argv[1]
lines = [l for l in open(p).readlines() if "require_internal_signature" not in l]
open(p, "w").writelines(lines)
PYEOF
run_test "require_internal_signature dropped from apply_tier: fails" "$FIX" 1 \
    "'require_internal_signature' not applied by apply_tier"

# --- (c) a row's tier quietly changed must fail, naming the group ---
# internal_routes flipped to SelfGated is exactly the "serve it ungated" edit the old
# per-builder grep could not see either; the row pin is what makes it visible.
FIX="${FIXTURE_DIR}/tier_flip"
copy_module "$FIX"
python3 - "$FIX/mod.rs" <<'PYEOF'
import sys
p = sys.argv[1]
s = open(p).read()
s = s.replace(
    'key: "internal_routes", tier: Tier::InternalHmac(SignatureKind::Reconcile)',
    'key: "internal_routes", tier: Tier::SelfGated')
open(p, "w").write(s)
PYEOF
run_test "internal_routes tier flipped to SelfGated: fails" "$FIX" 1 \
    "table row changed"

# The cron doors back to SelfGated: the gate would run inside each handler again, after the method
# router's 405-with-Allow and the extractors' 400s had already answered an anonymous caller.
FIX="${FIXTURE_DIR}/cron_tier_flip"
copy_module "$FIX"
python3 - "$FIX/mod.rs" <<'PYEOF'
import sys
p = sys.argv[1]
s = open(p).read()
old = 'key: "embed_internal_routes", tier: Tier::CronSecret'
assert old in s
s = s.replace(old, 'key: "embed_internal_routes", tier: Tier::SelfGated')
open(p, "w").write(s)
PYEOF
run_test "embed_internal_routes tier flipped back to SelfGated: fails" "$FIX" 1 \
    "table row changed"

# The CronSecret arm losing its gate serves every cron door ungated.
FIX="${FIXTURE_DIR}/cron_gate_dropped"
copy_module "$FIX"
python3 - "$FIX/mod.rs" <<'PYEOF'
import sys
p = sys.argv[1]
s = open(p).read()
old = "            cron_secret::require_cron_secret,\n"
assert old in s
s = s.replace(old, "            relay_trust::require_relay_trust,\n")
open(p, "w").write(s)
PYEOF
run_test "CronSecret arm without require_cron_secret: fails" "$FIX" 1 \
    "'cron_secret::require_cron_secret' not applied by apply_tier"

# The intake back to SelfGated: the attestation would be checked in the handler again, after the
# method router's 405-with-Allow, the body read and `100 Continue` had answered an unattested caller.
FIX="${FIXTURE_DIR}/intake_tier_flip"
copy_module "$FIX"
python3 - "$FIX/mod.rs" <<'PYEOF2'
import sys
p = sys.argv[1]
s = open(p).read()
old = 'key: "webhook_intake_routes", tier: Tier::BrokerAttested'
assert old in s
s = s.replace(old, 'key: "webhook_intake_routes", tier: Tier::SelfGated')
open(p, "w").write(s)
PYEOF2
run_test "webhook_intake_routes tier flipped back to SelfGated: fails" "$FIX" 1 \
    "table row changed"

# The intake marked Exempt: an attested caller's precondition header would reach a handler that
# honours none, unrefused.
FIX="${FIXTURE_DIR}/intake_precondition_exempt"
copy_module "$FIX"
python3 - "$FIX/mod.rs" <<'PYEOF2'
import sys
p = sys.argv[1]
s = open(p).read()
old = 'serves: Serves::AppOnly, preconditions: Preconditions::Refused, anonymous: Anonymous::Refused, rate_limit: None },'
row = [l for l in s.splitlines() if 'key: "webhook_intake_routes"' in l][0]
assert old in row
s = s.replace(row, row.replace('Preconditions::Refused', 'Preconditions::Exempt'))
open(p, "w").write(s)
PYEOF2
run_test "webhook_intake_routes preconditions flipped to Exempt: fails" "$FIX" 1 \
    "table row changed"

# A refused group declared public: an unauthenticated caller would be told the group's answers
# stand, which the review set never granted.
FIX="${FIXTURE_DIR}/gated_declared_public"
copy_module "$FIX"
python3 - "$FIX/mod.rs" <<'PYEOF2'
import sys
p = sys.argv[1]
s = open(p).read()
row = [l for l in s.splitlines() if 'key: "gated_routes"' in l][0]
assert 'anonymous: Anonymous::Refused' in row
s = s.replace(row, row.replace('anonymous: Anonymous::Refused', 'anonymous: Anonymous::Public("x")'))
open(p, "w").write(s)
PYEOF2
run_test "gated_routes declared Anonymous::Public: fails" "$FIX" 1 \
    "table row changed"

# create_app's fallback no longer looks the caller up: an unmatched path would answer an
# unauthenticated caller 404 again, naming it unmatched.
FIX="${FIXTURE_DIR}/fallback_changed"
copy_module "$FIX"
python3 - "$FIX/mod.rs" <<'PYEOF2'
import sys
p = sys.argv[1]
s = open(p).read()
old = "const FALLBACK: Fallback = Fallback::LookupThenNotFound;"
assert old in s
s = s.replace(old, "const FALLBACK: Fallback = Fallback::Refused;")
open(p, "w").write(s)
PYEOF2
run_test "FALLBACK changed: fails" "$FIX" 1 \
    "table row changed"

# The BrokerAttested arm losing its gate serves the intake unattested.
FIX="${FIXTURE_DIR}/intake_gate_dropped"
copy_module "$FIX"
python3 - "$FIX/mod.rs" <<'PYEOF2'
import sys
p = sys.argv[1]
s = open(p).read()
old = "            broker_attested::require_broker_attestation,\n"
assert old in s
s = s.replace(old, "            relay_trust::require_relay_trust,\n")
open(p, "w").write(s)
PYEOF2
run_test "BrokerAttested arm without require_broker_attestation: fails" "$FIX" 1 \
    "'broker_attested::require_broker_attestation' not applied by apply_tier"

# A cron handler mounted from another group would be served under that group's gate, not the
# CronSecret tier's.
FIX="${FIXTURE_DIR}/cron_handler_elsewhere"
copy_module "$FIX"
python3 - "$FIX/public.rs" <<'PYEOF2'
import sys
p = sys.argv[1]
s = open(p).read()
s += "\n// fixture\nfn _stray() { let _ = crate::handlers::region::dispatch; }\n"
open(p, "w").write(s)
PYEOF2
run_test "a cron handler named in another routes file: fails" "$FIX" 1 \
    "handlers::region::dispatch (gated by embed_internal.rs's tier) is also named in"

# The same handler mounted through an aliased import names no `handlers::<mod>::<fn>` path at all.
FIX="${FIXTURE_DIR}/cron_handler_aliased"
copy_module "$FIX"
python3 - "$FIX/slack_link_public.rs" <<'PYEOF2'
import sys
p = sys.argv[1]
s = open(p).read()
s = s.replace("use crate::handlers;", "use crate::handlers;\nuse crate::handlers::erasure as e;", 1)
open(p, "w").write(s)
PYEOF2
run_test "a handlers module imported under an alias: fails" "$FIX" 1 \
    "imports handlers other than plainly: use crate::handlers::erasure as e;"


# --- (d) a builder that stops consuming the table must fail ---
# The internal function assembling its own router is a parallel wiring path the row pins
# cannot see; the mount-from-table assertion is what catches it.
FIX="${FIXTURE_DIR}/internal_app_off_table"
copy_module "$FIX"
python3 - "$FIX/mod.rs" <<'PYEOF'
import sys
p = sys.argv[1]
s = open(p).read()
marker = "pub fn create_internal_app"
head, tail = s.split(marker, 1)
body, rest = tail.split("\n}", 1)
body = body.replace("app = app.merge(mount_group(&group, &state));", "// removed")
open(p, "w").write(head + marker + body + "\n}" + rest)
PYEOF
run_test "create_internal_app not mounting from the table: fails" "$FIX" 1 \
    "does not mount from the route table"

# --- (e) a renamed/removed app builder is caught rather than silently skipped ---
FIX="${FIXTURE_DIR}/renamed_builder"
copy_module "$FIX"
python3 - "$FIX/mod.rs" <<'PYEOF'
import sys
p = sys.argv[1]
s = open(p).read()
s = s.replace("pub fn create_internal_app(", "pub fn create_system_app(", 1)
open(p, "w").write(s)
PYEOF
run_test "create_internal_app renamed: fails loudly" "$FIX" 1 \
    "does not mount from the route table"

# --- (e) a builder that mounts early in a long body still passes ---
# The mount-from-table check once piped the builder's body into `grep -q`. grep exits at the
# `mount_group` line, so an awk with more of the body to write died of SIGPIPE, and `pipefail` read
# the match as "does not mount from the route table". It happened under load. Here a body longer than
# a pipe buffer forces it on every run: awk has more than 64 KiB left to write when grep exits.
FIX="${FIXTURE_DIR}/long_builder"
copy_module "$FIX"
python3 - "$FIX/mod.rs" <<'PYEOF'
import sys
p = sys.argv[1]
s = open(p).read()
mount = "            app = app.merge(mount_group(&group, &state));\n"
marker = "pub fn create_internal_app"
head, tail = s.split(marker, 1)
assert mount in tail, "create_internal_app no longer mounts with the expected line"
pad = "".join(f"    // padding line {i:05d}: a builder body longer than one pipe buffer\n" for i in range(10000))
tail = tail.replace(mount, mount + pad, 1)
open(p, "w").write(head + marker + tail)
PYEOF
run_test "create_internal_app mounting early in a long body: passes" "$FIX" 0

# --- (f) a row's build fn pointed at another group's fn must fail ---
# The one-token edit the table made easy: swap the gated row's build fn for public's and every
# (key, tier) pin stays textually true while the gated API mounts with no middleware at all.
FIX="${FIXTURE_DIR}/build_fn_swap"
copy_module "$FIX"
python3 - "$FIX/mod.rs" <<'PYEOF'
import sys
p = sys.argv[1]
s = open(p).read()
s = s.replace(
    'Group { key: "gated_routes", tier: Tier::Gated, build: Documented(gated_routes),',
    'Group { key: "gated_routes", tier: Tier::Gated, build: Documented(public_routes),')
open(p, "w").write(s)
PYEOF
run_test "gated row's build fn swapped to public_routes: fails" "$FIX" 1 \
    "table row changed"

# --- (g) a row's serves column flipped must fail ---
# webhook_intake (the broker-attestation door) gaining BothBuilders puts it on the second
# deployed Vercel function with zero signal; the reverse flip un-serves a signature group.
FIX="${FIXTURE_DIR}/serves_flip"
copy_module "$FIX"
python3 - "$FIX/mod.rs" <<'PYEOF'
import sys
p = sys.argv[1]
s = open(p).read()
s = s.replace(
    'key: "webhook_intake_routes", tier: Tier::BrokerAttested, build: Undocumented(webhook_intake_routes), body_limit: None, serves: Serves::AppOnly',
    'key: "webhook_intake_routes", tier: Tier::BrokerAttested, build: Undocumented(webhook_intake_routes), body_limit: None, serves: Serves::BothBuilders')
open(p, "w").write(s)
PYEOF
run_test "webhook row's serves flipped to BothBuilders: fails" "$FIX" 1 \
    "table row changed"

# --- (g2) a scoped handler mounted in the admin group must fail the membership check ---
# The admin ledger gates per act family and lets an actor read their own acts, so it is NOT
# admin-only. Mounted in admin.rs it would be published under the `Admin` tag as admin-only.
FIX="${FIXTURE_DIR}/scoped_in_admin"
copy_module "$FIX"
python3 - "$FIX/admin.rs" <<'PYEOF'
import sys
p = sys.argv[1]
s = open(p).read()
marker = "        .routes(routes!(handlers::machine_clients::rebind))"
assert marker in s, "admin.rs marker missing"
s = s.replace(marker, marker + "\n        .routes(routes!(handlers::admin_ledger::list))", 1)
open(p, "w").write(s)
PYEOF
run_test "scoped handler mounted in admin_routes: fails" "$FIX" 1 \
    "does not mint the &SystemAdmin proof"

# --- (h) a middleware pair swapped inside a tier arm must fail the order pin ---
# Presence-greps stay green through a swap; the order pin is what catches it.
FIX="${FIXTURE_DIR}/order_swap"
copy_module "$FIX"
python3 - "$FIX/mod.rs" <<'PYEOF'
import sys
p = sys.argv[1]
s = open(p).read()
gated_arm = s.split("Tier::Gated => router", 1)[1].split("Tier::InternalHmac", 1)[0]
swapped = gated_arm.replace(
    "system_access::require_system_access,\n            ))\n            .layer(from_fn_with_state(state.clone(), auth::require_auth))",
    "auth::require_auth,\n            ))\n            .layer(from_fn_with_state(state.clone(), system_access::require_system_access))", 1)
assert swapped != gated_arm, "swap did not apply"
s = s.replace(gated_arm, swapped, 1)
open(p, "w").write(s)
PYEOF
run_test "Gated arm's auth/system-access pair swapped: fails" "$FIX" 1 \
    "order pin"

# --- (i) the order pins are bounded by arm: a name missing from its OWN arm fails even when a later
#     arm still has it ---
# The Gated arm losing require_system_access while HumanGated keeps it: an unbounded sequential
# search would find HumanGated's occurrence and pass over a gated tier that admits the unapproved.
FIX="${FIXTURE_DIR}/gated_arm_no_system_access"
copy_module "$FIX"
python3 - "$FIX/mod.rs" <<'PYEOF'
import sys
p = sys.argv[1]
s = open(p).read()
head, rest = s.split("Tier::Gated => router", 1)
arm, tail = rest.split("Tier::HumanGated =>", 1)
cut = """            .layer(from_fn_with_state(
                state.clone(),
                system_access::require_system_access,
            ))
"""
assert cut in arm, "Gated arm's system-access layer not found"
s = head + "Tier::Gated => router" + arm.replace(cut, "", 1) + "Tier::HumanGated =>" + tail
open(p, "w").write(s)
PYEOF
run_test "Gated arm missing require_system_access (HumanGated still has it): fails" "$FIX" 1 \
    "'system_access::require_system_access' not found in apply_tier's 'Tier::Gated =>' arm"

# The admin tier losing its machine refusal while HumanAuthOnly keeps one.
FIX="${FIXTURE_DIR}/human_gated_no_refusal"
copy_module "$FIX"
python3 - "$FIX/mod.rs" <<'PYEOF'
import sys
p = sys.argv[1]
s = open(p).read()
head, rest = s.split("Tier::HumanGated => router", 1)
arm, tail = rest.split("Tier::InternalHmac", 1)
cut = "            .layer(from_fn(auth::refuse_machine))\n"
assert cut in arm, "HumanGated arm's refusal not found"
s = head + "Tier::HumanGated => router" + arm.replace(cut, "", 1) + "Tier::InternalHmac" + tail
open(p, "w").write(s)
PYEOF
run_test "HumanGated arm missing refuse_machine (HumanAuthOnly still has it): fails" "$FIX" 1 \
    "'auth::refuse_machine' not found in apply_tier's 'Tier::HumanGated =>' arm"

# The refusal moved INNER to require_system_access — composed from the Gated arm instead of spelled
# out: an unapproved machine would be told it lacks system access, not that it is a machine.
FIX="${FIXTURE_DIR}/human_gated_refusal_innermost"
copy_module "$FIX"
python3 - "$FIX/mod.rs" <<'PYEOF'
import sys
p = sys.argv[1]
s = open(p).read()
head, rest = s.split("Tier::HumanGated => router", 1)
arm, tail = rest.split("Tier::InternalHmac", 1)
refusal = "            .layer(from_fn(auth::refuse_machine))\n"
assert refusal in arm
arm = arm.replace(refusal, "", 1)
arm = "\n" + refusal + arm.lstrip("\n")
s = head + "Tier::HumanGated => router" + arm + "Tier::InternalHmac" + tail
open(p, "w").write(s)
PYEOF
run_test "HumanGated refusal moved inner to require_system_access: fails" "$FIX" 1 \
    "'auth::refuse_machine' not found in apply_tier's 'Tier::HumanGated =>' arm (after offset"

# --- (j) a human-only row quietly moved to a machine-admitting tier fails ---
FIX="${FIXTURE_DIR}/admin_tier_admits_machines"
copy_module "$FIX"
python3 - "$FIX/mod.rs" <<'PYEOF'
import sys
p = sys.argv[1]
s = open(p).read()
a = 'key: "admin_routes", tier: Tier::HumanGated,'
assert a in s
s = s.replace(a, 'key: "admin_routes", tier: Tier::Gated,', 1)
open(p, "w").write(s)
PYEOF
run_test "admin_routes tier relaxed to Gated: fails" "$FIX" 1 \
    "table row changed"

# --- (k) the machine-admitting status group gaining a handler fails ---
FIX="${FIXTURE_DIR}/status_group_grows"
copy_module "$FIX"
python3 - "$FIX/auth_only.rs" <<'PYEOF'
import sys
p = sys.argv[1]
s = open(p).read()
a = "OpenApiRouter::new().routes(routes!(handlers::profiles::get))"
assert a in s
s = s.replace(a, a + "\n        .routes(routes!(handlers::profiles::update))", 1)
open(p, "w").write(s)
PYEOF
run_test "a handler added to auth_only_status_routes: fails" "$FIX" 1 \
    "the auth_only_status group's handler set changed"

# --- (l) a handler that names no identity extractor fails (e) ---
FIX_SRC="${FIXTURE_DIR}/src_no_extractor"
cp -R "$REAL_API_SRC" "$FIX_SRC"
python3 - "$FIX_SRC/handlers/access.rs" <<'PYEOF'
import sys
p = sys.argv[1]
s = open(p).read()
a = "    State(state): State<AppState>,\n    _auth: AuthUser,\n) -> ApiResult<Json<PublicSystemSettings>> {"
assert a in s, "get_settings signature not found"
s = s.replace(a, "    State(state): State<AppState>,\n) -> ApiResult<Json<PublicSystemSettings>> {", 1)
open(p, "w").write(s)
PYEOF
FIX_HANDLERS_DIR="$FIX_SRC/handlers" FIX_API_SRC_DIR="$FIX_SRC"
run_test "an auth-covered handler with no extractor: fails" "$REAL_ROUTES" 1 \
    "names no identity extractor"
unset FIX_HANDLERS_DIR FIX_API_SRC_DIR

# A mounted handler whose signature cannot be found has no extractor count to check, so (e) must
# fail on it by name rather than skip it.
FIX_SRC="${FIXTURE_DIR}/src_signature_missing"
cp -R "$REAL_API_SRC" "$FIX_SRC"
python3 - "$FIX_SRC/handlers/access.rs" <<'PYEOF'
import sys
p = sys.argv[1]
s = open(p).read()
a = "pub async fn get_settings("
assert s.count(a) == 1, "get_settings signature not found exactly once"
s = s.replace(a, "pub async fn get_settings_renamed(", 1)
open(p, "w").write(s)
PYEOF
FIX_HANDLERS_DIR="$FIX_SRC/handlers" FIX_API_SRC_DIR="$FIX_SRC"
run_test "an auth-covered handler whose signature is not found: fails" "$REAL_ROUTES" 1 \
    "auth-covered handler handlers::access::get_settings: signature not found"
unset FIX_HANDLERS_DIR FIX_API_SRC_DIR

# --- (m) a new machine-admitting (AnyPrincipal) handler fails (f) ---
FIX_SRC="${FIXTURE_DIR}/src_new_any_principal"
cp -R "$REAL_API_SRC" "$FIX_SRC"
python3 - "$FIX_SRC/handlers/access.rs" <<'PYEOF'
import sys
p = sys.argv[1]
s = open(p).read()
a = "    _auth: AuthUser,\n) -> ApiResult<Json<PublicSystemSettings>> {"
assert a in s, "get_settings signature not found"
s = s.replace(a, "    _auth: AnyPrincipal,\n) -> ApiResult<Json<PublicSystemSettings>> {", 1)
open(p, "w").write(s)
PYEOF
FIX_HANDLERS_DIR="$FIX_SRC/handlers" FIX_API_SRC_DIR="$FIX_SRC"
run_test "a handler newly taking AnyPrincipal: fails" "$REAL_ROUTES" 1 \
    "the set of machine-admitting (AnyPrincipal) handlers changed"
unset FIX_HANDLERS_DIR FIX_API_SRC_DIR

# --- (m2) a new AnyPrincipal handler with a long signature still fails (f) ---
# A regression pin: the AnyPrincipal set must be read from the whole signature, however long. A
# reader that stopped at the matching line while its producer was still writing would lose the
# match under `pipefail`, and a signature longer than a pipe buffer after its AnyPrincipal line is
# the input that would expose it. The current auditor reads the signature with no such pipe.
FIX_SRC="${FIXTURE_DIR}/src_new_any_principal_long"
cp -R "$REAL_API_SRC" "$FIX_SRC"
python3 - "$FIX_SRC/handlers/access.rs" <<'PYEOF'
import sys
p = sys.argv[1]
s = open(p).read()
a = "    _auth: AuthUser,\n) -> ApiResult<Json<PublicSystemSettings>> {"
assert a in s, "get_settings signature not found"
pad = "".join(f"    // padding line {i:05d}: a signature longer than one pipe buffer\n" for i in range(10000))
s = s.replace(a, "    _auth: AnyPrincipal,\n" + pad + ") -> ApiResult<Json<PublicSystemSettings>> {", 1)
open(p, "w").write(s)
PYEOF
FIX_HANDLERS_DIR="$FIX_SRC/handlers" FIX_API_SRC_DIR="$FIX_SRC"
run_test "a handler newly taking AnyPrincipal, in a long signature: fails" "$REAL_ROUTES" 1 \
    "the set of machine-admitting (AnyPrincipal) handlers changed"
unset FIX_HANDLERS_DIR FIX_API_SRC_DIR

# --- (n) a raw caller proof read from extensions outside middleware/ fails (g) ---
# Two spellings: the field form on one line, and a method form split across lines with a
# path-qualified type — the second is what a line grep for a bare type name misses.
for spelling in field split; do
  FIX_SRC="${FIXTURE_DIR}/src_raw_proof_${spelling}"
  cp -R "$REAL_API_SRC" "$FIX_SRC"
  python3 - "$FIX_SRC/handlers/health.rs" "$spelling" <<'PYEOF'
import sys
p, spelling = sys.argv[1], sys.argv[2]
s = open(p).read()
if spelling == "field":
    s += "\nfn peek(parts: &axum::http::request::Parts) -> bool { parts.extensions.get::<Caller>().is_some() }\n"
else:
    s += "\nfn peek(req: &axum::http::Request<axum::body::Body>) -> bool {\n    req.extensions()\n        .get::<temper_services::auth::Caller>()\n        .is_some()\n}\n"
open(p, "w").write(s)
PYEOF
  FIX_HANDLERS_DIR="$FIX_SRC/handlers" FIX_API_SRC_DIR="$FIX_SRC"
  run_test "a raw Caller read from extensions outside middleware (${spelling}): fails" "$REAL_ROUTES" 1 \
      "a raw caller proof read from request extensions outside middleware/"
  unset FIX_HANDLERS_DIR FIX_API_SRC_DIR
done

# --- (o) a route an auth-covered group mounts by anything but its handler's path fails (h) ---
# Three spellings the name-based checks and the refusal table cannot see: a handler through an
# aliased module import, a raw `.route(` (no OpenAPI entry either), and a `.merge(` of a router
# that is not a group function.
for spelling in alias raw_route foreign_merge; do
  FIX="${FIXTURE_DIR}/unnamed_mount_${spelling}"
  copy_module "$FIX"
  python3 - "$FIX/gated.rs" "$spelling" <<'PYEOF2'
import sys
p, spelling = sys.argv[1], sys.argv[2]
s = open(p).read()
a = "use crate::handlers;\n"
assert a in s
b = "        .routes(routes!(handlers::resources::get_content))"
assert b in s
if spelling == "alias":
    s = s.replace(a, a + "use crate::handlers::teams as t;\n", 1)
    s = s.replace(b, b + "\n        .routes(routes!(t::create))", 1)
elif spelling == "raw_route":
    s = s.replace(b, b + '\n        .route("/api/probe", axum::routing::post(handlers::teams::create))', 1)
else:
    s = s.replace(b, b + "\n        .merge(probe_router())", 1)
open(p, "w").write(s)
PYEOF2
  run_test "an auth-covered group mounting a route by ${spelling}: fails" "$FIX" 1 \
      "an auth-covered group mounts a route not named handlers::<mod>::<fn>"
done

# --- (p) the HumanAuthOnly arm losing its machine refusal fails (bounded order pin) ---
FIX="${FIXTURE_DIR}/human_auth_only_no_refusal"
copy_module "$FIX"
python3 - "$FIX/mod.rs" <<'PYEOF2'
import sys
p = sys.argv[1]
s = open(p).read()
head, rest = s.split("Tier::HumanAuthOnly => router", 1)
arm, tail = rest.split("Tier::Gated =>", 1)
cut = "            .layer(from_fn(auth::refuse_machine))\n"
assert cut in arm, "HumanAuthOnly arm's refusal not found"
s = head + "Tier::HumanAuthOnly => router" + arm.replace(cut, "", 1) + "Tier::Gated =>" + tail
open(p, "w").write(s)
PYEOF2
run_test "HumanAuthOnly arm missing refuse_machine: fails" "$FIX" 1 \
    "'auth::refuse_machine' not found in apply_tier's 'Tier::HumanAuthOnly =>' arm"

# --- (q) the person-only self-service row relaxed to the machine-admitting tier fails ---
FIX="${FIXTURE_DIR}/auth_only_tier_admits_machines"
copy_module "$FIX"
python3 - "$FIX/mod.rs" <<'PYEOF2'
import sys
p = sys.argv[1]
s = open(p).read()
a = 'key: "auth_only_routes", tier: Tier::HumanAuthOnly,'
assert a in s
s = s.replace(a, 'key: "auth_only_routes", tier: Tier::AuthOnly,', 1)
open(p, "w").write(s)
PYEOF2
run_test "auth_only_routes tier relaxed to AuthOnly: fails" "$FIX" 1 \
    "table row changed"

# --- (r) a handler naming two identity extractors fails (e) ---
FIX_SRC="${FIXTURE_DIR}/src_two_extractors"
cp -R "$REAL_API_SRC" "$FIX_SRC"
python3 - "$FIX_SRC/handlers/access.rs" <<'PYEOF2'
import sys
p = sys.argv[1]
s = open(p).read()
a = "    _auth: AuthUser,\n) -> ApiResult<Json<PublicSystemSettings>> {"
assert a in s, "get_settings signature not found"
s = s.replace(a, "    _auth: AuthUser,\n    _also: AnyPrincipal,\n) -> ApiResult<Json<PublicSystemSettings>> {", 1)
open(p, "w").write(s)
PYEOF2
FIX_HANDLERS_DIR="$FIX_SRC/handlers" FIX_API_SRC_DIR="$FIX_SRC"
run_test "an auth-covered handler naming two extractors: fails" "$REAL_ROUTES" 1 \
    "names 2 identity extractors"
unset FIX_HANDLERS_DIR FIX_API_SRC_DIR

# --- (s) an identity extractor imported under another name fails (e2) ---
FIX_SRC="${FIXTURE_DIR}/src_aliased_extractor"
cp -R "$REAL_API_SRC" "$FIX_SRC"
python3 - "$FIX_SRC/handlers/health.rs" <<'PYEOF2'
import sys
p = sys.argv[1]
s = open(p).read()
s = "use crate::middleware::auth::AnyPrincipal as Person;\n" + s
open(p, "w").write(s)
PYEOF2
FIX_HANDLERS_DIR="$FIX_SRC/handlers" FIX_API_SRC_DIR="$FIX_SRC"
run_test "an identity extractor imported under another name: fails" "$REAL_ROUTES" 1 \
    "an identity extractor imported under another name"
unset FIX_HANDLERS_DIR FIX_API_SRC_DIR

# --- (t) a raw caller proof taken as an `Extension<…>` extractor fails (g) ---
FIX_SRC="${FIXTURE_DIR}/src_raw_proof_extension"
cp -R "$REAL_API_SRC" "$FIX_SRC"
python3 - "$FIX_SRC/handlers/health.rs" <<'PYEOF2'
import sys
p = sys.argv[1]
s = open(p).read()
s += "\nasync fn peek(axum::Extension(_c): axum::Extension<Caller>) {}\n"
open(p, "w").write(s)
PYEOF2
FIX_HANDLERS_DIR="$FIX_SRC/handlers" FIX_API_SRC_DIR="$FIX_SRC"
run_test "a raw Caller taken as Extension<…> outside middleware: fails" "$REAL_ROUTES" 1 \
    "a raw caller proof read from request extensions outside middleware/"
unset FIX_HANDLERS_DIR FIX_API_SRC_DIR

# --- (u) the evasions the first cut of (h) missed ---
# A test-only item or a comment naming `#[cfg(test)]` must not end the scan; a `.routes(` of a
# helper, a braced or renaming import, and a `.merge(` of a non-group router all fail.
for spelling in cfg_test_use cfg_test_comment helper_call braced_use renamed_macro foreign_group_merge; do
  FIX="${FIXTURE_DIR}/evasion_${spelling}"
  copy_module "$FIX"
  python3 - "$FIX/gated.rs" "$spelling" <<'PYEOF2'
import sys
p, spelling = sys.argv[1], sys.argv[2]
s = open(p).read()
a = "use crate::handlers;\n"
assert a in s
b = "        .routes(routes!(handlers::resources::get_content))"
assert b in s
if spelling == "cfg_test_use":
    s = s.replace(a, a + "#[cfg(test)]\nuse std::fmt;\nuse crate::handlers::teams as t;\n", 1)
    s = s.replace(b, b + "\n        .routes(routes!(t::create))", 1)
elif spelling == "cfg_test_comment":
    s = s.replace(a, a + "// see #[cfg(test)] below\nuse crate::handlers::teams as t;\n", 1)
    s = s.replace(b, b + "\n        .routes(routes!(t::create))", 1)
elif spelling == "helper_call":
    s = s.replace(b, b + "\n        .routes(probe())", 1)
elif spelling == "braced_use":
    s = s.replace(a, a + "use crate::{handlers::teams as t};\n", 1)
    s = s.replace(b, b + "\n        .routes(routes!(t::create))", 1)
elif spelling == "renamed_macro":
    s = s.replace("use utoipa_axum::routes;\n", "use utoipa_axum::routes;\nuse utoipa_axum::routes as r;\n", 1)
else:
    s = s.replace(b, b + "\n        .merge(extra_routes())", 1)
open(p, "w").write(s)
PYEOF2
  run_test "an auth-covered group mounting by ${spelling}: fails" "$FIX" 1 \
      "an auth-covered group mounts a route not named handlers::<mod>::<fn>"
done

# --- (v) an identity extractor redefined by a type alias fails (e2) ---
FIX_SRC="${FIXTURE_DIR}/src_type_alias_extractor"
cp -R "$REAL_API_SRC" "$FIX_SRC"
python3 - "$FIX_SRC/handlers/access.rs" <<'PYEOF2'
import sys
p = sys.argv[1]
s = open(p).read()
s = "type AuthUser = crate::middleware::auth::AnyPrincipal;\n" + s
open(p, "w").write(s)
PYEOF2
FIX_HANDLERS_DIR="$FIX_SRC/handlers" FIX_API_SRC_DIR="$FIX_SRC"
run_test "an identity extractor redefined by a type alias: fails" "$REAL_ROUTES" 1 \
    "an identity extractor imported under another name"
unset FIX_HANDLERS_DIR FIX_API_SRC_DIR

# --- (w) no test module, wherever it sits, hides what follows it; nor does a string or comment ---
for spelling in test_mod_decl test_mod_block test_mod_pub_crate block_comment url_string call_form; do
  FIX="${FIXTURE_DIR}/scan_${spelling}"
  copy_module "$FIX"
  python3 - "$FIX/gated.rs" "$spelling" <<'PYEOF2'
import sys
p, spelling = sys.argv[1], sys.argv[2]
s = open(p).read()
a = "use crate::handlers;\n"
assert a in s
b = "        .routes(routes!(handlers::resources::get_content))"
assert b in s
alias = "use crate::handlers::teams as t;\n"
mount = b + "\n        .routes(routes!(t::create))"
if spelling == "test_mod_decl":
    s = s.replace(a, a + "#[cfg(test)]\nmod tests;\n" + alias, 1).replace(b, mount, 1)
elif spelling == "test_mod_block":
    s = s.replace(a, a + "#[cfg(test)]\n\n\nmod probe {\n    fn x() { let _ = \"}\"; }\n}\n" + alias, 1).replace(b, mount, 1)
elif spelling == "test_mod_pub_crate":
    s = s.replace(a, a + "#[cfg(test)]\npub(crate) mod probe {}\n" + alias, 1).replace(b, mount, 1)
elif spelling == "block_comment":
    s = s.replace(a, a + "/*\n#[cfg(test)]\nmod x\n*/\n" + alias, 1).replace(b, mount, 1)
elif spelling == "url_string":
    s = s.replace(b, b + '.layer(tag("http://x")).route("/evil", axum::routing::get(handlers::teams::create))', 1)
else:
    s = s.replace(b, b + '\n        ;\n    let _ = OpenApiRouter::route(OpenApiRouter::new(), "/evil", axum::routing::get(handlers::teams::create))', 1)
open(p, "w").write(s)
PYEOF2
  run_test "a mount hidden by ${spelling}: fails" "$FIX" 1 \
      "an auth-covered group mounts a route not named handlers::<mod>::<fn>"
done

# --- (x) a route module nested under routes/ (read by no check) fails ---
FIX="${FIXTURE_DIR}/nested_routes_file"
copy_module "$FIX"
mkdir -p "$FIX/gated"
printf 'pub(super) fn admin_routes() {}\n' > "$FIX/gated/inner.rs"
run_test "a Rust file nested under routes/: fails" "$FIX" 1 \
    "a Rust file nested under the routes module"

# --- (y) the lexer fails closed: a raw or multi-line string cannot open a comment that hides a
#     mount, a char-literal brace cannot misplace a test module's end, and a router method passed
#     as a path is a mount ---
for spelling in raw_string_slash_star multiline_string_slash_star char_brace_in_test_mod method_path; do
  FIX="${FIXTURE_DIR}/lexer_${spelling}"
  copy_module "$FIX"
  python3 - "$FIX/gated.rs" "$spelling" <<'PYEOF2'
import sys
p, spelling = sys.argv[1], sys.argv[2]
s = open(p).read()
b = "        .routes(routes!(handlers::resources::get_content))"
assert b in s
evil = '\n        .route("/evil", axum::routing::get(handlers::teams::create))'
if spelling == "raw_string_slash_star":
    s = s.replace(b, b + '\n        .layer(make_layer(r#"say "hi /* glob"#))' + evil, 1)
elif spelling == "multiline_string_slash_star":
    s = s.replace(b, b + '\n        .layer(make_layer("first line\nsrc/* glob"))' + evil, 1)
elif spelling == "char_brace_in_test_mod":
    s += "\n#[cfg(test)]\nmod probe {\n    const OPEN: char = '{';\n}\n\nfn extra() { OpenApiRouter::new()" + evil + "; }\n"
else:
    s = s.replace(b, b + "\n        ;\n    let _ = [OpenApiRouter::new()].into_iter().fold(OpenApiRouter::new(), OpenApiRouter::merge)", 1)
open(p, "w").write(s)
PYEOF2
  run_test "a mount hidden by ${spelling}: fails" "$FIX" 1 \
      "an auth-covered group mounts a route not named handlers::<mod>::<fn>"
done

# --- (p) the precondition designation and placement ---
# A cron row marked Refused would change what the admitted cron caller gets for a precondition
# header (the crons are exempt by ruling); a gated row marked Exempt would drop a client's
# precondition unrefused. The designation is part of
# the pinned row, so either flip is a row change.
FIX="${FIXTURE_DIR}/precondition_designation_flip"
copy_module "$FIX"
python3 - "$FIX/mod.rs" <<'PYEOF'
import sys, re
p = sys.argv[1]
s = open(p).read()
s, n = re.subn(r'(key: "embed_internal_routes".*preconditions: )Preconditions::Exempt\("[^"]*"\)',
               r'\1Preconditions::Refused', s)
assert n == 1, n
open(p, "w").write(s)
PYEOF
run_test "embed_internal_routes designation flipped to Refused: fails" "$FIX" 1 \
    "table row changed"

FIX="${FIXTURE_DIR}/precondition_gated_exempted"
copy_module "$FIX"
python3 - "$FIX/mod.rs" <<'PYEOF'
import sys
p = sys.argv[1]
s = open(p).read()
old = 'key: "gated_routes", tier: Tier::Gated, build: Documented(gated_routes), body_limit: None, serves: Serves::AppOnly, preconditions: Preconditions::Refused'
assert old in s
s = s.replace(old, old.replace('Preconditions::Refused', 'Preconditions::Exempt("x")'), 1)
open(p, "w").write(s)
PYEOF
run_test "gated_routes designation flipped to Exempt: fails" "$FIX" 1 \
    "table row changed"

# The layer moved back to the transport level: it would run before authentication again.
FIX="${FIXTURE_DIR}/precondition_at_transport"
copy_module "$FIX"
python3 - "$FIX/mod.rs" <<'PYEOF'
import sys
p = sys.argv[1]
s = open(p).read()
marker = "let cors = temper_services::cors::CorsPolicy::new(&state.config.cors_origins);"
assert marker in s
s = s.replace(marker, marker + "\n    let app = app.layer(from_fn(preconditions::refuse_unhonoured_preconditions));", 1)
open(p, "w").write(s)
PYEOF
run_test "precondition layer applied in apply_transport_layers: fails" "$FIX" 1 \
    "refuse_unhonoured_preconditions is applied 2 times"

# The layer applied AFTER apply_tier would be OUTER to the gates, so a refused caller meets it.
FIX="${FIXTURE_DIR}/precondition_outside_tier"
copy_module "$FIX"
python3 - "$FIX/mod.rs" <<'PYEOF'
import sys, re
p = sys.argv[1]
s = open(p).read()
s, n = re.subn(r"    let router = match group\.preconditions \{.*?\n    \};\n    apply_tier\(router, group\.tier, state\)",
               "    let router = apply_tier(router, group.tier, state);\n    match group.preconditions {\n        Preconditions::Refused => router.layer(from_fn(preconditions::refuse_unhonoured_preconditions)),\n        _ => router,\n    }",
               s, count=1, flags=re.S)
assert n == 1, n
open(p, "w").write(s)
PYEOF
run_test "precondition layer applied after apply_tier: fails" "$FIX" 1 \
    "does not apply refuse_unhonoured_preconditions to Refused groups before apply_tier"

# The arms swapped: Refused groups get nothing and every other group gets the layer.
FIX="${FIXTURE_DIR}/precondition_arms_swapped"
copy_module "$FIX"
python3 - "$FIX/mod.rs" <<'PYEOF'
import sys, re
p = sys.argv[1]
s = open(p).read()
s, n = re.subn(r"        Preconditions::Refused => \{\n(.*?)\n        \}\n        Preconditions::Exempt\(_\) => router,",
               r"        Preconditions::Refused => router,\n        Preconditions::Exempt(_) => {\n\1\n        }",
               s, count=1, flags=re.S)
assert n == 1, n
open(p, "w").write(s)
PYEOF
run_test "precondition match arms swapped: fails" "$FIX" 1 \
    "does not apply refuse_unhonoured_preconditions to Refused groups before apply_tier"

# The layer added in an app builder rather than the transport function.
FIX="${FIXTURE_DIR}/precondition_in_builder"
copy_module "$FIX"
python3 - "$FIX/mod.rs" <<'PYEOF'
import sys
p = sys.argv[1]
s = open(p).read()
marker = "    apply_transport_layers(app, state, FALLBACK)\n}\n\n/// The internal/system-only app"
assert marker in s
s = s.replace(marker, "    let app = app.layer(from_fn(preconditions::refuse_unhonoured_preconditions));\n" + marker, 1)
open(p, "w").write(s)
PYEOF
run_test "precondition layer applied in create_app: fails" "$FIX" 1 \
    "refuse_unhonoured_preconditions is applied 2 times"

# A second, outer layer wrapped around apply_tier's result, with the correct arm left in place.
FIX="${FIXTURE_DIR}/precondition_around_tier"
copy_module "$FIX"
python3 - "$FIX/mod.rs" <<'PYEOF'
import sys
p = sys.argv[1]
s = open(p).read()
old = "    apply_tier(router, group.tier, state)\n}"
assert old in s
s = s.replace(old, "    apply_tier(router, group.tier, state).layer(from_fn(preconditions::refuse_unhonoured_preconditions))\n}", 1)
open(p, "w").write(s)
PYEOF
run_test "precondition layer also wrapped around apply_tier: fails" "$FIX" 1 \
    "refuse_unhonoured_preconditions is applied 2 times"

# The layer added inside a tier arm, outside a gate.
FIX="${FIXTURE_DIR}/precondition_in_tier_arm"
copy_module "$FIX"
python3 - "$FIX/mod.rs" <<'PYEOF'
import sys
p = sys.argv[1]
s = open(p).read()
old = "Tier::AuthOnly => router.layer(from_fn_with_state(state.clone(), auth::require_auth)),"
assert old in s
s = s.replace(old, "Tier::AuthOnly => router.layer(from_fn_with_state(state.clone(), auth::require_auth)).layer(from_fn(preconditions::refuse_unhonoured_preconditions)),", 1)
open(p, "w").write(s)
PYEOF
run_test "precondition layer added in an apply_tier arm: fails" "$FIX" 1 \
    "refuse_unhonoured_preconditions is applied 2 times"

# The match split so the layer rides the Exempt arm and Refused gets nothing.
FIX="${FIXTURE_DIR}/precondition_on_exempt_arm"
copy_module "$FIX"
python3 - "$FIX/mod.rs" <<'PYEOF'
import sys, re
p = sys.argv[1]
s = open(p).read()
s, n = re.subn(r"        Preconditions::Refused => \{\n(.*?)\n        \}\n        Preconditions::Exempt\(_\) => router,",
               r"        Preconditions::Exempt(_) => {\n\1\n        }\n        Preconditions::Refused => router,",
               s, count=1, flags=re.S)
assert n == 1, n
open(p, "w").write(s)
PYEOF
run_test "precondition layer on the Exempt arm: fails" "$FIX" 1 \
    "does not apply refuse_unhonoured_preconditions to Refused groups before apply_tier"

echo ""
# --- (z) the per-principal budget's designation and placement ---
# A blob write group dropping its budget leaves that door unbounded while the operator's limit
# reads as live; the designation is part of the pinned row.
FIX="${FIXTURE_DIR}/budget_designation_dropped"
copy_module "$FIX"
python3 - "$FIX/mod.rs" <<'PYEOF'
import sys
p = sys.argv[1]
s = open(p).read()
row = [l for l in s.splitlines() if 'key: "blob_write_routes"' in l][0]
assert 'rate_limit: Some(PrincipalDoor::BlobWrite)' in row
s = s.replace(row, row.replace('rate_limit: Some(PrincipalDoor::BlobWrite)', 'rate_limit: None'))
open(p, "w").write(s)
PYEOF
run_test "blob_write_routes budget dropped: fails" "$FIX" 1 \
    "table row changed"

# The budget applied AFTER apply_tier would be OUTER to the gates, so a refused caller spends it.
FIX="${FIXTURE_DIR}/budget_outside_tier"
copy_module "$FIX"
python3 - "$FIX/mod.rs" <<'PYEOF'
import sys, re
p = sys.argv[1]
s = open(p).read()
s, n = re.subn(r"    let router = match group\.rate_limit \{.*?\n    \};\n", "", s, count=1, flags=re.S)
assert n == 1, n
s = s.replace("    apply_tier(router, group.tier, state)\n}",
              "    let router = apply_tier(router, group.tier, state);\n    match group.rate_limit {\n        Some(door) => router.route_layer(from_fn_with_state(principal_rate_limit::PrincipalLimit { state: state.clone(), door }, principal_rate_limit::require_principal_rate_limit)),\n        None => router,\n    }\n}", 1)
assert "let router = apply_tier(router, group.tier, state);" in s
open(p, "w").write(s)
PYEOF
run_test "budget applied outside apply_tier: fails" "$FIX" 1 \
    "does not apply require_principal_rate_limit from the row's rate_limit before apply_tier"

# A blob write door mounted in gated_routes carries no budget: (b1) must fail it.
FIX="${FIXTURE_DIR}/blob_write_door_unbudgeted"
copy_module "$FIX"
python3 - "$FIX/blob_doors.rs" "$FIX/gated.rs" <<'PYEOF'
import sys
doors, gated = sys.argv[1], sys.argv[2]
s = open(doors).read()
old = "        .routes(routes!(handlers::blobs::delete))\n"
assert old in s
open(doors, "w").write(s.replace(old, "", 1))
g = open(gated).read()
anchor = "        .routes(routes!(handlers::blobs::get))\n"
assert anchor in g
open(gated, "w").write(g.replace(anchor, anchor + "        .routes(routes!(handlers::blobs::delete))\n", 1))
PYEOF
run_test "blob delete mounted outside the budgeted groups: fails" "$FIX" 1 \
    "not reviewed as unbudgeted"

# An expensive door's row dropping its budget: the designation is part of the pinned row.
FIX="${FIXTURE_DIR}/list_budget_dropped"
copy_module "$FIX"
python3 - "$FIX/mod.rs" <<'PYEOF'
import sys
p = sys.argv[1]
s = open(p).read()
row = [l for l in s.splitlines() if 'key: "list_routes"' in l][0]
assert 'rate_limit: Some(PrincipalDoor::List)' in row
s = s.replace(row, row.replace('rate_limit: Some(PrincipalDoor::List)', 'rate_limit: None'))
open(p, "w").write(s)
PYEOF
run_test "list_routes budget dropped: fails" "$FIX" 1 \
    "table row changed"

# A budgeted handler mounted a second time in gated_routes is served unbudgeted there.
FIX="${FIXTURE_DIR}/graph_door_escaped"
copy_module "$FIX"
python3 - "$FIX/gated.rs" <<'PYEOF'
import sys
p = sys.argv[1]
g = open(p).read()
anchor = "        .routes(routes!(handlers::meta::get_meta))\n"
assert anchor in g
open(p, "w").write(g.replace(anchor, anchor + "        .routes(routes!(handlers::graph::traverse))\n", 1))
PYEOF
run_test "graph traverse also mounted in gated_routes: fails" "$FIX" 1 \
    "a budgeted handler is also mounted outside its budgeted group"

# A budgeted door moved out of its group altogether (back into gated_routes) leaves the group short.
FIX="${FIXTURE_DIR}/search_door_moved"
copy_module "$FIX"
python3 - "$FIX/budgeted.rs" "$FIX/gated.rs" <<'PYEOF'
import sys
budgeted, gated = sys.argv[1], sys.argv[2]
s = open(budgeted).read()
old = "OpenApiRouter::new().routes(routes!(handlers::search::search))"
assert old in s
open(budgeted, "w").write(s.replace(old, "OpenApiRouter::new()", 1))
g = open(gated).read()
anchor = "        .routes(routes!(handlers::meta::get_meta))\n"
assert anchor in g
open(gated, "w").write(g.replace(anchor, anchor + "        .routes(routes!(handlers::search::search))\n", 1))
PYEOF
run_test "search moved back into gated_routes: fails" "$FIX" 1 \
    "do not mount exactly the reviewed budgeted handlers"

# A cheap door added to a budgeted group would spend a budget nobody chose for it.
FIX="${FIXTURE_DIR}/cheap_door_budgeted"
copy_module "$FIX"
python3 - "$FIX/budgeted.rs" "$FIX/gated.rs" <<'PYEOF'
import sys
budgeted, gated = sys.argv[1], sys.argv[2]
s = open(budgeted).read()
old = "OpenApiRouter::new().routes(routes!(handlers::resources::list))"
assert old in s
open(budgeted, "w").write(s.replace(old, old + "\n        .routes(routes!(handlers::events::changes))", 1))
g = open(gated).read()
old = "        .routes(routes!(handlers::events::changes))\n"
assert old in g
open(gated, "w").write(g.replace(old, "", 1))
PYEOF
run_test "the change feed moved into list_routes: fails" "$FIX" 1 \
    "do not mount exactly the reviewed budgeted handlers"

# A new route under /api/graph/ mounted in gated_routes is a graph read that spends no graph budget.
# No name pin lists it, so only the path check (b1-graph) can fail it.
FIX="${FIXTURE_DIR}/graph_path_unbudgeted"
copy_module "$FIX"
FIX_SRC="${FIXTURE_DIR}/src_graph_path_unbudgeted"
cp -R "$REAL_API_SRC" "$FIX_SRC"
python3 - "$FIX_SRC/handlers/graph.rs" "$FIX/gated.rs" <<'PYEOF'
import sys
handlers, gated = sys.argv[1], sys.argv[2]
s = open(handlers).read()
s += '''
#[utoipa::path(get, path = "/api/graph/fixture", tag = "Graph", responses((status = 200)))]
pub async fn fixture_probe(
    State(state): State<AppState>,
    auth: AnyPrincipal,
) -> ApiResult<Json<()>> {
    let _ = (state, auth);
    Ok(Json(()))
}
'''
open(handlers, "w").write(s)
g = open(gated).read()
anchor = "        .routes(routes!(handlers::meta::get_meta))\n"
assert anchor in g
open(gated, "w").write(g.replace(anchor, anchor + "        .routes(routes!(handlers::graph::fixture_probe))\n", 1))
PYEOF
FIX_HANDLERS_DIR="$FIX_SRC/handlers" FIX_API_SRC_DIR="$FIX_SRC"
run_test "a new /api/graph/ route mounted in gated_routes: fails" "$FIX" 1 \
    "a route under /api/graph/ is mounted outside graph_routes"
unset FIX_HANDLERS_DIR FIX_API_SRC_DIR

echo "Results: ${PASS} passed, ${FAIL} failed (total: $((PASS + FAIL)))"
[ "$FAIL" -eq 0 ]
