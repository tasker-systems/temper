#!/usr/bin/env bash
# .github/scripts/test-audit-sdk-env-reads.sh
#
# Test harness for audit-sdk-env-reads.sh. Runs the auditor against the real clients/ tree and
# against fixture trees, asserting the exit code and that a failure NAMES the offending file.
#
# The bites are the reads a call-time test cannot see: one at module load (py, ts) and one at
# configure time (rb). The clean fixture carries what must NOT trip it: prose naming
# TEMPER_AUTH=ambient, and an environment read inside a generated tree.
#
#   bash .github/scripts/test-audit-sdk-env-reads.sh

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
AUDIT_SCRIPT="${SCRIPT_DIR}/audit-sdk-env-reads.sh"
PASS=0
FAIL=0

FIXTURE_DIR="$(mktemp -d)"
trap 'rm -rf "$FIXTURE_DIR"' EXIT

ok()  { echo "  PASS: $1"; PASS=$((PASS + 1)); }
bad() { echo "  FAIL: $1"; shift; printf '    %s\n' "$@"; FAIL=$((FAIL + 1)); }

# clean_tree NAME — a fixture clients/ root holding the three source trees, none reading the
# environment, and echo its path.
clean_tree() {
    local root="${FIXTURE_DIR}/$1"
    mkdir -p "${root}/temper-py/temper/generated" "${root}/temper-rb/lib/temper/generated" \
             "${root}/temper-ts/src/generated"
    cat > "${root}/temper-py/temper/credentials.py" <<'EOF'
class Ambient:
    """This is the CLI's `TEMPER_AUTH=ambient`; this package does not read that variable."""
EOF
    cat > "${root}/temper-py/temper/generated/configuration.py" <<'EOF'
import os
DEBUG = os.environ.get("TEMPER_AUTH")
EOF
    cat > "${root}/temper-rb/lib/temper/credentials.rb" <<'EOF'
# This is the CLI's TEMPER_AUTH=ambient; the gem does not read that variable.
class Ambient; end
EOF
    cat > "${root}/temper-rb/lib/temper/generated/configuration.rb" <<'EOF'
DEBUG = ENV['TEMPER_AUTH']
EOF
    cat > "${root}/temper-ts/src/credentials.ts" <<'EOF'
/** This is the CLI's `TEMPER_AUTH=ambient`; this package does not read that variable. */
export class Ambient {}
EOF
    cat > "${root}/temper-ts/src/generated/schema.ts" <<'EOF'
export const debug = process.env.TEMPER_AUTH;
EOF
    echo "$root"
}

# run_test NAME SCAN_ROOT EXPECTED_EXIT [EXPECTED_SUBSTRING]
run_test() {
    local test_name="$1" scan_root="$2" expected_exit="$3" expected_substr="${4:-}"
    local output actual_exit
    set +e
    output="$(SCAN_ROOT="$scan_root" bash "$AUDIT_SCRIPT" 2>&1)"
    actual_exit=$?
    set -e

    if [ "$actual_exit" -ne "$expected_exit" ]; then
        bad "$test_name" "expected exit=${expected_exit} actual exit=${actual_exit}" "output: ${output}"
        return
    fi
    if [ -n "$expected_substr" ] && ! printf '%s' "$output" | grep -qF -- "$expected_substr"; then
        bad "$test_name" "exit matched but expected text missing: ${expected_substr}" "output: ${output}"
        return
    fi
    ok "$test_name"
}

echo "Running audit-sdk-env-reads.sh tests..."
echo ""

# --- the real tree ---
run_test "real clients/ tree: no environment read" "clients" 0

# --- the clean fixture: prose and generated code do not trip it ---
run_test "clean fixture: prose and generated reads pass" "$(clean_tree clean)" 0

# --- bites: each one read a call-time witness cannot see ---
T="$(clean_tree py-module-load)"
cat > "${T}/temper-py/temper/connection.py" <<'EOF'
import os
_MODE = os.environ.get("AMBIENT_MODE")
EOF
run_test "py: os.environ at module load" "$T" 1 "temper-py/temper/connection.py"

T="$(clean_tree py-getenv)"
cat > "${T}/temper-py/temper/connection.py" <<'EOF'
from os import getenv
def configure():
    return getenv("X")
EOF
run_test "py: from os import getenv" "$T" 1 "temper-py/temper/connection.py"

T="$(clean_tree rb-configure-time)"
cat > "${T}/temper-rb/lib/temper/connection.rb" <<'EOF'
def build_generated_config
  ambient = ENV.fetch('X', nil)
end
EOF
run_test "rb: ENV at configure time" "$T" 1 "temper-rb/lib/temper/connection.rb"

T="$(clean_tree ts-module-load)"
cat > "${T}/temper-ts/src/auth-fetch.ts" <<'EOF'
const mode = process.env.X;
EOF
run_test "ts: process.env at module load" "$T" 1 "temper-ts/src/auth-fetch.ts"

T="$(clean_tree ts-import-meta)"
cat > "${T}/temper-ts/src/client.ts" <<'EOF'
const mode = import.meta.env.X;
EOF
run_test "ts: import.meta.env" "$T" 1 "temper-ts/src/client.ts"

T="$(clean_tree literal)"
cat > "${T}/temper-ts/src/client.ts" <<'EOF'
const name = "TEMPER_AUTH";
EOF
run_test "any: TEMPER_AUTH as a string literal" "$T" 1 "temper-ts/src/client.ts"

# --- a missing tree fails rather than scanning nothing ---
T="$(clean_tree missing)"
rm -rf "${T}/temper-rb"
run_test "a missing library tree fails closed" "$T" 1 "is not a directory"

echo ""
echo "Results: ${PASS} passed, ${FAIL} failed (total: $((PASS + FAIL)))"
[ "$FAIL" -eq 0 ]
