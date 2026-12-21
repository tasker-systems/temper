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
# THE HELPERS. Each SDK's opt-in environment helper is exempt by exact path, and only the package
# entry point may import it. For each SDK: the helper's read passes in the helper's file and fails
# in any other file, a file of the helper's name in another directory included; the entry point's
# import passes, and the same import from any other file fails, an entry point's name in another
# directory included, and the helper's full path nested deeper in the tree. No file calls a helper,
# the entry point included. These cases feed their file on a here-string, never a pipe: a pipe
# would run them in a subshell and drop their failures from the count.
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
# Credentials.from_env is the caller's to call.
HTTP_ENV_VAR = 1
FIELDS = from_env_fields(credentials_from_env_ok: 1)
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

# allowed NAME RELATIVE_PATH — a clean tree plus one file, read from stdin, that must PASS the audit.
allowed() {
    local name="$1" rel="$2" tree
    N=$((N + 1))
    tree="$(clean_tree "allowed-${N}")"
    mkdir -p "$(dirname "${tree}/${rel}")"
    cat > "${tree}/${rel}"
    run_test "$name" "$tree" 0
}

# The reads each SDK's opt-in helper makes, written once so the allowed case and its bites carry
# the same text: only the path differs.
PY_HELPER_READ='import os

def credentials_from_env(env=os.environ):
    return env.get("TEMPER_AUTH")
'
RB_HELPER_READ="def from_env(env = ENV)
  env['TEMPER_AUTH']
end
"
TS_HELPER_READ='export function credentialsFromEnv(env = process.env) {
  return env["TEMPER_AUTH"];
}
'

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
bite "ts globalThis process: = globalThis.process" temper-ts/src/x.ts <<'EOF'
const p = globalThis.process;
EOF
bite "ts globalThis process: destructured from globalThis.process" temper-ts/src/x.ts <<'EOF'
const { env } = globalThis.process;
EOF
bite "ts globalThis process: = globalThis?.process" temper-ts/src/x.ts <<'EOF'
const p = globalThis?.process;
EOF
bite "ts globalThis process: a cast, (globalThis as any).process" temper-ts/src/x.ts <<'EOF'
const p = (globalThis as any).process;
EOF

# --- any language ---
bite "literal: TEMPER_AUTH as a ts string" temper-ts/src/x.ts <<'EOF'
use("TEMPER_AUTH");
EOF
bite "literal: TEMPER_AUTH as a py string" temper-py/temper/x.py <<'EOF'
NAME = 'TEMPER_AUTH'
EOF

# --- the opt-in helpers: exactly one file per SDK may read the environment ---
allowed "py helper: the helper file may read the environment" \
    temper-py/temper/_credentials_from_env.py <<< "$PY_HELPER_READ"
bite "py helper: the same read in the public name's file fails" \
    temper-py/temper/credentials_from_env.py <<< "$PY_HELPER_READ"
bite "py helper: the helper's name in another directory fails" \
    temper-py/temper/sub/_credentials_from_env.py <<< "$PY_HELPER_READ"
allowed "rb helper: the helper file may read the environment" \
    temper-rb/lib/temper/credentials_from_env.rb <<< "$RB_HELPER_READ"
bite "rb helper: the same read in another file fails" \
    temper-rb/lib/temper/credentials.rb <<< "$RB_HELPER_READ"
bite "rb helper: the helper's name in another directory fails" \
    temper-rb/lib/credentials_from_env.rb <<< "$RB_HELPER_READ"
allowed "ts helper: the helper file may read the environment" \
    temper-ts/src/credentials-from-env.ts <<< "$TS_HELPER_READ"
bite "ts helper: the same read in another file fails" \
    temper-ts/src/credentials.ts <<< "$TS_HELPER_READ"
bite "ts helper: the helper's name in another directory fails" \
    temper-ts/src/sub/credentials-from-env.ts <<< "$TS_HELPER_READ"
bite "py helper: the helper's full path nested deeper fails" \
    temper-py/temper/vendor/temper-py/temper/_credentials_from_env.py <<< "$PY_HELPER_READ"
bite "rb helper: the helper's full path nested deeper fails" \
    temper-rb/lib/vendor/temper-rb/lib/temper/credentials_from_env.rb <<< "$RB_HELPER_READ"
bite "ts helper: the helper's full path nested deeper fails" \
    temper-ts/src/vendor/temper-ts/src/credentials-from-env.ts <<< "$TS_HELPER_READ"

# --- only the package entry point may import a helper ---
allowed "py entry: __init__.py may import the helper" temper-py/temper/__init__.py <<'EOF'
from temper._credentials_from_env import credentials_from_env
EOF
bite "py import: from temper._credentials_from_env" temper-py/temper/client.py <<'EOF'
from temper._credentials_from_env import credentials_from_env
EOF
bite "py import: from ._credentials_from_env" temper-py/temper/client.py <<'EOF'
from ._credentials_from_env import credentials_from_env
EOF
bite "py import: import temper._credentials_from_env" temper-py/temper/client.py <<'EOF'
import json, temper._credentials_from_env
EOF
bite "py import: from temper import it, one line" temper-py/temper/client.py <<'EOF'
from temper import Client, _credentials_from_env
EOF
bite "py import: from . import it, one line" temper-py/temper/client.py <<'EOF'
from . import _credentials_from_env
EOF
bite "py import: a bare name in a parenthesised list" temper-py/temper/client.py <<'EOF'
from temper import (
    _credentials_from_env,
)
EOF
bite "py import: the module named in a string" temper-py/temper/client.py <<'EOF'
helper = importlib.import_module("temper._credentials_from_env")
EOF
bite "py import: the relative module named in a string" temper-py/temper/client.py <<'EOF'
helper = importlib.import_module("._credentials_from_env", "temper")
EOF
bite "py import: a bare name with as in a parenthesised list" temper-py/temper/client.py <<'EOF'
from temper import (
    _credentials_from_env as helper,
)
EOF
bite "py import: a bare name closing a parenthesised list" temper-py/temper/client.py <<'EOF'
from temper import (
    _credentials_from_env)
EOF
bite "py import: a subpackage's __init__.py is not the entry point" temper-py/temper/sub/__init__.py <<'EOF'
from temper._credentials_from_env import credentials_from_env
EOF
allowed "rb entry: lib/temper.rb may require the helper" temper-rb/lib/temper.rb <<'EOF'
require 'temper/credentials_from_env'
EOF
bite "rb import: require of the helper" temper-rb/lib/temper/client.rb <<'EOF'
require 'temper/credentials_from_env'
EOF
bite "rb import: require_relative with .rb" temper-rb/lib/temper/client.rb <<'EOF'
require_relative "credentials_from_env.rb"
EOF
bite "rb import: autoload" temper-rb/lib/temper/client.rb <<'EOF'
autoload :FromEnv, 'temper/credentials_from_env'
EOF
bite "rb import: a temper.rb below lib is not the entry point" temper-rb/lib/temper/temper.rb <<'EOF'
require 'temper/credentials_from_env'
EOF
allowed "ts entry: src/index.ts may import the helper" temper-ts/src/index.ts <<'EOF'
export { credentialsFromEnv } from "./credentials-from-env.js";
EOF
bite "ts import: import of the helper" temper-ts/src/client.ts <<'EOF'
import { credentialsFromEnv } from "./credentials-from-env.js";
EOF
bite "ts import: an extensionless export-from" temper-ts/src/client.ts <<'EOF'
export * from './credentials-from-env';
EOF
bite "ts import: a dynamic import" temper-ts/src/client.ts <<'EOF'
const helper = await import(`../src/credentials-from-env.ts`);
EOF
bite "ts import: an index.ts below src is not the entry point" temper-ts/src/sub/index.ts <<'EOF'
export { credentialsFromEnv } from "../credentials-from-env.js";
EOF

# --- no file calls a helper, the entry point included ---
bite "py call: the entry point calls the helper at import" temper-py/temper/__init__.py <<'EOF'
from temper._credentials_from_env import credentials_from_env
_DEFAULT = credentials_from_env()
EOF
bite "py call: through the private module's attribute" temper-py/temper/client.py <<'EOF'
import temper
X = temper._credentials_from_env.credentials_from_env()
EOF
bite "ts call: the entry point calls the helper at load" temper-ts/src/index.ts <<'EOF'
export { credentialsFromEnv } from "./credentials-from-env.js";
export const defaultCredentials = credentialsFromEnv();
EOF
bite "ts call: through the entry point's re-export" temper-ts/src/client.ts <<'EOF'
import { credentialsFromEnv } from "./index.js";
const c = credentialsFromEnv();
EOF
bite "rb call: the entry point calls the helper at load" temper-rb/lib/temper.rb <<'EOF'
require 'temper/credentials_from_env'
Temper::DEFAULT = Temper::Credentials.from_env
EOF
bite "rb call: another gem file calls .from_env with no require" temper-rb/lib/temper/client.rb <<'EOF'
creds = Credentials.from_env({})
EOF
bite "rb call: ::from_env" temper-rb/lib/temper/client.rb <<'EOF'
creds = Temper::Credentials::from_env({})
EOF
bite "rb call: send(:from_env)" temper-rb/lib/temper/client.rb <<'EOF'
creds = Temper::Credentials.public_send(:from_env, {})
EOF
bite "rb call: a receiverless from_env inside Temper::Credentials" temper-rb/lib/temper/credentials.rb <<'EOF'
module Temper
  module Credentials
    def self.default = from_env
  end
end
EOF
bite "rb call: a receiverless from_env with arguments" temper-rb/lib/temper/credentials.rb <<'EOF'
module Temper
  module Credentials
    DEFAULT = from_env({})
  end
end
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
