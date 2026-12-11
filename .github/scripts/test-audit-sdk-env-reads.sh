#!/usr/bin/env bash
# .github/scripts/test-audit-sdk-env-reads.sh
#
# Test harness for audit-sdk-env-reads.sh. Runs the auditor against the real clients/ tree and
# against fixture trees, asserting the exit code and that a failure NAMES the offending file.
#
# ONE FIXTURE PER CLAUSE, and per alternative inside a clause. Each bite below is written so that
# the clause it names is the only one that matches it: delete any single clause, or any single
# alternative from one, and the bite written for it passes the audit and this harness fails. The
# clean fixture carries what must NOT trip it: prose in comments, names that merely contain a
# forbidden word, and reads inside the three generated trees.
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
"""This is the CLI's `TEMPER_AUTH=ambient`; this package does not read that variable."""
# Never imports os: the credential is the caller's choice.
import json
from temper.osutil import helper
import ospath_helper
EOF
    cat > "${root}/temper-py/temper/generated/configuration.py" <<'EOF'
import os
DEBUG = os.environ.get("TEMPER_AUTH")
EOF
    cat > "${root}/temper-rb/lib/temper/credentials.rb" <<'EOF'
# ENV is never read here; this is the CLI's TEMPER_AUTH=ambient.
HTTP_ENV_VAR = 1
EOF
    cat > "${root}/temper-rb/lib/temper/generated/configuration.rb" <<'EOF'
DEBUG = ENV['TEMPER_AUTH']
EOF
    cat > "${root}/temper-rb/lib/temper/generated.rb" <<'EOF'
DEBUG = ENV.fetch('X', nil)
EOF
    cat > "${root}/temper-ts/src/credentials.ts" <<'EOF'
/**
 * This is the CLI's `TEMPER_AUTH=ambient`; no token is ever in the process. Pass it along.
 */
/** Set "TEMPER_AUTH" in the CLI */
// never touches process.env
export const processed = 1;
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

# bite NAME RELATIVE_PATH — a clean tree plus one file, read from stdin, that must fail the audit
# and be named in its output.
N=0
bite() {
    local name="$1" rel="$2" tree
    N=$((N + 1))
    tree="$(clean_tree "bite-${N}")"
    mkdir -p "$(dirname "${tree}/${rel}")"
    cat > "${tree}/${rel}"
    run_test "$name" "$tree" 1 "$rel"
}

echo "Running audit-sdk-env-reads.sh tests..."
echo ""

# --- the real tree, and what must not trip it ---
run_test "real clients/ tree: no environment read" "clients" 0
run_test "clean fixture: comments, near-miss names and the generated trees pass" "$(clean_tree clean)" 0

# --- temper-py ---
bite "py import: import os as an alias" temper-py/temper/x.py <<'EOF'
import os as _o
X = _o.environ["A"]
EOF
bite "py import: import posix" temper-py/temper/x.py <<'EOF'
import posix
X = posix.environ
EOF
bite "py import: import nt" temper-py/temper/x.py <<'EOF'
import nt
EOF
bite "py import: os later in an import list" temper-py/temper/x.py <<'EOF'
import sys, os
EOF
bite "py import: import os.path binds os" temper-py/temper/x.py <<'EOF'
import os.path
EOF
bite "py from-import: a multi-line from os import" temper-py/temper/x.py <<'EOF'
from os import (
    environ,
)
EOF
bite "py from-import: from os import *" temper-py/temper/x.py <<'EOF'
from os import *
EOF
bite "py os attribute: os.environ on an os from elsewhere" temper-py/temper/x.py <<'EOF'
from temper._compat import os
X = os.environ["A"]
EOF
bite "py os attribute: os.environb" temper-py/temper/x.py <<'EOF'
from temper._compat import os
X = os.environb
EOF
bite "py os attribute: os.putenv" temper-py/temper/x.py <<'EOF'
from temper._compat import os
os.putenv("A", "b")
EOF
bite "py getenv call: getenv however imported" temper-py/temper/x.py <<'EOF'
from temper._compat import getenv
X = getenv("A")
EOF
bite "py dynamic import: __import__(\"os\")" temper-py/temper/x.py <<'EOF'
X = __import__("os").environ
EOF
bite "py dynamic import: import_module(\"posix\")" temper-py/temper/x.py <<'EOF'
X = importlib.import_module("posix").environ
EOF
bite "py dotenv: from dotenv import" temper-py/temper/x.py <<'EOF'
from dotenv import load_dotenv
EOF

# --- temper-rb ---
bite "rb ENV: ENV.fetch at configure time" temper-rb/lib/temper/x.rb <<'EOF'
def build_generated_config
  ENV.fetch('A', nil)
end
EOF
bite "rb ENV: Object.const_get(:ENV)" temper-rb/lib/temper/x.rb <<'EOF'
x = Object.const_get(:ENV)
EOF

# --- temper-ts ---
bite "ts process member: process.env" temper-ts/src/x.ts <<'EOF'
use(process.env.A);
EOF
bite "ts process member: process?.env" temper-ts/src/x.ts <<'EOF'
use(process?.env?.A);
EOF
bite "ts process member: process[\"env\"]" temper-ts/src/x.ts <<'EOF'
use(process["env"].A);
EOF
bite "ts process member: globalThis.process.env" temper-ts/src/x.ts <<'EOF'
use(globalThis.process.env.A);
EOF
bite "ts process alias: const { env } = process" temper-ts/src/x.ts <<'EOF'
const { env } = process;
EOF
bite "ts process import: from \"node:process\"" temper-ts/src/x.ts <<'EOF'
import { env } from "node:process";
EOF
bite "ts process import: require(\"process\")" temper-ts/src/x.ts <<'EOF'
const p = require("process");
EOF
bite "ts import.meta.env" temper-ts/src/x.ts <<'EOF'
use(import.meta.env.A);
EOF
bite "ts Deno.env" temper-ts/src/x.ts <<'EOF'
use(Deno.env.get("A"));
EOF
bite "ts Bun.env" temper-ts/src/x.ts <<'EOF'
use(Bun.env.A);
EOF
bite "ts: code after a closed block comment is still read" temper-ts/src/x.ts <<'EOF'
/* the mode */ use(process.env.A);
EOF
bite "ts: a .mts file is scanned" temper-ts/src/x.mts <<'EOF'
use(process.env.A);
EOF

# --- any language ---
bite "literal: TEMPER_AUTH as a ts string" temper-ts/src/x.ts <<'EOF'
use("TEMPER_AUTH");
EOF
bite "literal: TEMPER_AUTH as a py string" temper-py/temper/x.py <<'EOF'
NAME = 'TEMPER_AUTH'
EOF

# --- scope ---
bite "scope: only the known generated trees are excluded" temper-ts/src/util/generated/x.ts <<'EOF'
use(process.env.A);
EOF

T="$(clean_tree missing)"
rm -rf "${T}/temper-rb"
run_test "scope: a missing library tree fails closed" "$T" 1 "is not a directory"

T="$(clean_tree empty)"
rm -f "${T}/temper-ts/src/credentials.ts"
run_test "scope: a tree with no source files fails closed" "$T" 1 "no source files"

echo ""
echo "Results: ${PASS} passed, ${FAIL} failed (total: $((PASS + FAIL)))"
[ "$FAIL" -eq 0 ]
