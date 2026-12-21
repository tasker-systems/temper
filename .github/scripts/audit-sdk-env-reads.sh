#!/usr/bin/env bash
# audit-sdk-env-reads.sh — SDK code reads no environment variable, except each SDK's one opt-in
# helper, which a caller must call.
#
# WHY THIS EXISTS
# ---------------
# temper-py, temper-rb and temper-ts take their credential from the caller: a BearerToken, a
# ClientCredentials, or Ambient for a host whose egress proxy attaches the token. The headless
# machine-credential contract (docs/concepts/trust-boundary.md, "Machine principals and headless
# sessions") gives each SDK exactly one place that reads the environment: an opt-in helper the
# caller calls, which takes the environment as a parameter and resolves TEMPER_AUTH, TEMPER_TOKEN
# and TEMPER_M2M_* by the contract's rules. Nothing else in an SDK reads it, because a client that
# chose a credential from the environment on its own would let a variable set for some other
# process quietly turn a BearerToken client into one that sends no Authorization header — and
# behind an egress proxy that request runs as the proxy's identity. The steward's history is the
# cost of precedence discovered from the environment: its schedules and its MCP connection picked
# different credentials from the same variables.
#
# Each library has a call-time test that sets TEMPER_AUTH=ambient and checks a BearerToken client
# still sends its bearer. Those cannot see a read at module load, or at configure time, or one taken
# before the test set the variable. This reads the source instead.
#
# THE HELPERS — exempt from every clause below, by exact path under SCAN_ROOT, and nothing else:
#   temper-py/temper/_credentials_from_env.py
#   temper-rb/lib/temper/credentials_from_env.rb
#   temper-ts/src/credentials-from-env.ts
# A path is compared as a whole string: no glob, no basename match, no directory allowance. A file
# of the same name anywhere else is scanned. A helper that does not exist yet exempts nothing.
#
# WHO MAY IMPORT A HELPER — only the package entry point, which re-exports it for the caller:
#   temper-py/temper/__init__.py, temper-ts/src/index.ts, temper-rb/lib/temper.rb
# Any other scanned file that imports the helper module fails, so no SDK code reaches it on the
# caller's behalf:
#   py: the private module _credentials_from_env: `from temper._credentials_from_env` or
#       `from ._credentials_from_env`, `import temper._credentials_from_env`, `from temper import
#       ... _credentials_from_env` (or `from .`) on one line, a line in a parenthesised import
#       list that is the bare name, and the dotted module name in a string (import_module,
#       __import__).
#   ts: a string literal naming a path that ends in /credentials-from-env, with or without an
#       extension: an import, an export-from, a dynamic import() or a require.
#   rb: a string literal naming credentials_from_env as a path, with or without a directory or
#       .rb: require, require_relative, load or autoload.
#
# WHO MAY CALL A HELPER — no scanned file, the entry point included: the entry point imports and
# re-exports the helper and never calls it, so nothing in an SDK reads the environment at load or
# on the caller's behalf. A call is the helper's name followed by an argument list:
#   py: `credentials_from_env(`, however the name arrived (a direct import, the package's
#       re-export, `temper._credentials_from_env.credentials_from_env(`).
#   ts: `credentialsFromEnv(`.
#   rb: `from_env` as a word, with a receiver (`Credentials.from_env`, `::from_env`), without one
#       (`from_env` inside Temper::Credentials, which the helper reopens) or as a symbol (`send`),
#       the gem's only from_env being the helper's: the gem's entry point requires the helper, so
#       any gem file could otherwise call it without a require of its own.
# A string that names the call trips these too, outside a whole-line comment: a refusal message or
# docstring says "the environment helper", not the call.
#
# WHAT IT FORBIDS — keyed on the import or the identifier, not on one spelling of the read
#   py: importing os, posix or nt at all (`import os`, `import os.path`, `import sys, os`,
#       `from os import ...` on one line or several), __import__ or import_module of one of them,
#       importing dotenv, any `os.environ`, `os.environb`, `os.getenv` or `os.putenv`, and a
#       call to `getenv(` however it arrived. The hand-written package imports none of these.
#   rb: the ENV constant, as a word (`ENV.fetch`, `ENV[...]`, `const_get(:ENV)`).
#   ts: `process` followed by `.`, `?.` or `[`; `= process`; globalThis and `process` in one
#       statement (`globalThis.process`, `globalThis?.process`, `(globalThis as any).process`); an
#       import or require of "process" or "node:process"; import.meta.env, Deno.env and Bun.env.
#   any: TEMPER_AUTH inside a string literal, quoted on both sides.
#
# COMMENTS. A line that is wholly a comment is skipped: `#` in py and rb; `//`, and a line that
# opens or continues a block comment (`/*`, `*`) in ts, unless code follows a `*/` on it.
# Anything else is read as code, trailing comments and python docstrings included, so prose there
# that names a forbidden spelling trips this. Reword it.
#
# SCOPE: clients/temper-py/temper (*.py, *.pyi), clients/temper-rb/lib (*.rb) and
# clients/temper-ts/src (*.ts, *.mts, *.cts, *.tsx), excluding exactly the generated trees:
# temper-py/temper/generated, temper-rb/lib/temper/generated and its loader generated.rb, and
# temper-ts/src/generated. A directory named `generated` anywhere else is scanned. A tree that is
# missing, or holds no source file of its language, FAILS: a scan of nothing passes while
# asserting nothing.
#
# NOT CHECKED
#   - indirection the patterns cannot see: getattr(sys.modules[...], ...), globalThis[name],
#     a module that re-exports an environment reader under another name.
#   - what a dependency reads. Faraday honours the proxy variables (http_proxy and friends), and
#     so would requests; temper-py uses urllib3, which does not.
#   - tests, which may set the environment to prove the libraries ignore it.
#   - what a helper reads. An exempt file is exempt from every clause; that it reads only the
#     contract's variables is review's and the SDK's own tests' to hold.
#   - a helper reached without its name and an argument list: bound to another name first
#     (`f = credentials_from_env; f()`), looked up by a string (getattr, `obj[name]`), passed as
#     a value, or in ts called as `credentialsFromEnv?.()` or `credentialsFromEnv.call(...)`. The
#     call clauses see the name called, not every route to the function.
#   - process taken from globalThis by destructuring (`const { process: p } = globalThis`) or
#     passed as an argument (`use(process)`): matching either would also match ordinary code.
#
# USAGE
#   bash .github/scripts/audit-sdk-env-reads.sh
#
# SCAN_ROOT points the audit at a fixture tree in place of clients/ (see
# test-audit-sdk-env-reads.sh).

set -euo pipefail
cd "$(git rev-parse --show-toplevel)"

SCAN_ROOT="${SCAN_ROOT:-clients}"

# One clause per line: <name><TAB><extended regex>. Each runs on its own so a hit names its clause,
# and test-audit-sdk-env-reads.sh carries a bite for every clause and every alternative in one.
read -r -d '' PY_CLAUSES <<'EOF' || true
import of os, posix or nt	^[[:space:]]*import[[:space:]]+([^#]*[[:space:],])?(os|posix|nt)([.[:space:],]|$)
from-import of os, posix or nt	^[[:space:]]*from[[:space:]]+(os|posix|nt)([.[:space:]]|$)
dynamic import of os, posix or nt	(__import__|import_module)[[:space:]]*\([[:space:]]*["'](os|posix|nt)["'.]
import of dotenv	^[[:space:]]*(from|import)[[:space:]]+dotenv([.[:space:]]|$)
os environment attribute	\bos\.(environ|environb|getenv|putenv)\b
getenv call	\bgetenv[[:space:]]*\(
EOF
read -r -d '' RB_CLAUSES <<'EOF' || true
the ENV constant	\bENV\b
EOF
read -r -d '' TS_CLAUSES <<'EOF' || true
process member	\bprocess[[:space:]]*(\.|\?\.|\[)
process alias	=[[:space:]]*process\b
globalThis process	\bglobalThis\b[^;]*\bprocess\b
process import	(from[[:space:]]*|require[[:space:]]*\([[:space:]]*)["'](node:)?process["']
import.meta.env	\bimport\.meta\.env\b
Deno.env	\bDeno\.env\b
Bun.env	\bBun\.env\b
EOF
LITERAL_CLAUSE="TEMPER_AUTH literal	[\"'\`]TEMPER_AUTH[\"'\`]"

# Calling the opt-in helper, run on every scanned file, the package entry point included.
read -r -d '' PY_CALL_CLAUSES <<'EOF' || true
helper call	\bcredentials_from_env[[:space:]]*\(
EOF
read -r -d '' RB_CALL_CLAUSES <<'EOF' || true
helper call	\bfrom_env\b
EOF
read -r -d '' TS_CALL_CLAUSES <<'EOF' || true
helper call	\bcredentialsFromEnv[[:space:]]*\(
EOF

# Importing the opt-in helper, run on every scanned file but the package entry point.
read -r -d '' PY_IMPORT_CLAUSES <<'EOF' || true
helper import: from the helper module	^[[:space:]]*from[[:space:]]+(temper)?\.+_credentials_from_env([.[:space:]]|$)
helper import: import the helper module	^[[:space:]]*import[[:space:]]+([^#]*[[:space:],])?temper\._credentials_from_env([.[:space:],]|$)
helper import: from the package, one line	^[[:space:]]*from[[:space:]]+(temper|\.+)[[:space:]]+import[[:space:]].*\b_credentials_from_env\b
helper import: a bare name in an import list	^[[:space:]]*_credentials_from_env[[:space:]]*(as[[:space:]]+[A-Za-z_][A-Za-z0-9_]*[[:space:]]*)?,?[[:space:]]*\)?[[:space:]]*$
helper import: the module named in a string	["'](temper)?\._credentials_from_env["']
EOF
read -r -d '' RB_IMPORT_CLAUSES <<'EOF' || true
helper import: the helper path in a string	["']([^"']*/)?credentials_from_env(\.rb)?["']
EOF
read -r -d '' TS_IMPORT_CLAUSES <<'EOF' || true
helper import: the helper path in a string	["'`][^"'`]*/credentials-from-env(\.[cm]?[jt]s)?["'`]
EOF

# The opt-in helpers, one per SDK, relative to SCAN_ROOT. Compared as exact strings by is_helper.
HELPERS=(
    "temper-py/temper/_credentials_from_env.py"
    "temper-rb/lib/temper/credentials_from_env.rb"
    "temper-ts/src/credentials-from-env.ts"
)

is_helper() {
    local candidate="$1" helper
    for helper in "${HELPERS[@]}"; do
        [[ "$candidate" == "${SCAN_ROOT}/${helper}" ]] && return 0
    done
    return 1
}

fail=0
hits=""

# Drop grep hits (file:line:content) whose content is wholly a comment in LANG.
drop_comments() {
    awk -v lang="$1" '
    {
        content = $0
        sub(/^[^:]*:[0-9]+:/, "", content)
        if (lang == "py" || lang == "rb") {
            if (content ~ /^[ \t]*#/) next
        } else {
            if (content ~ /^[ \t]*\/\//) next
            if (content ~ /^[ \t]*(\/\*|\*)/) {
                p = index(content, "*/")
                if (p == 0) next
                if (substr(content, p + 2) ~ /^[ \t]*$/) next
            }
        }
        print
    }'
}

# run_clauses LANG CLAUSES FILES... — grep each clause over FILES, appending named hits.
run_clauses() {
    local lang="$1" clauses="$2" clause re found
    shift 2
    [[ $# -gt 0 ]] || return 0
    while IFS=$'\t' read -r clause re; do
        [[ -n "$clause" ]] || continue
        found="$( (grep -nHE -e "$re" -- "$@" || true) | drop_comments "$lang" )"
        if [[ -n "$found" ]]; then
            hits="${hits}[${clause}]"$'\n'"${found}"$'\n'
        fi
    done <<< "$clauses"
}

# scan LANG TREE CLAUSES CALL_CLAUSES IMPORT_CLAUSES ENTRY_POINT -- NAMES... -- EXCLUDED_PATHS...
scan() {
    local lang="$1" tree="$2" clauses="$3" call_clauses="$4" import_clauses="$5" entry="$6"
    shift 6
    local names=() excluded=()
    [[ "$1" == "--" ]] && shift
    while [[ $# -gt 0 && "$1" != "--" ]]; do names+=("$1"); shift; done
    [[ $# -gt 0 ]] && shift
    excluded=("$@")

    if [[ ! -d "$tree" ]]; then
        echo "audit-sdk-env-reads: FAIL — ${tree} is not a directory." >&2
        echo "  A scan of nothing passes while asserting nothing; a library moved or SCAN_ROOT is wrong." >&2
        fail=1
        return
    fi

    local find_args=("$tree") path name first=1
    for path in "${excluded[@]}"; do
        find_args+=(-path "$path" -prune -o)
    done
    find_args+=(-type f "(")
    for name in "${names[@]}"; do
        if [[ "$first" -eq 0 ]]; then find_args+=(-o); fi
        find_args+=(-name "$name")
        first=0
    done
    find_args+=(")" -print)

    local files=()
    while IFS= read -r path; do
        is_helper "$path" && continue
        files+=("$path")
    done < <(find "${find_args[@]}" | sort)

    if [[ "${#files[@]}" -eq 0 ]]; then
        echo "audit-sdk-env-reads: FAIL — ${tree} holds no source files matching ${names[*]}." >&2
        echo "  A scan of nothing passes while asserting nothing; the sources moved or changed extension." >&2
        fail=1
        return
    fi

    run_clauses "$lang" "${clauses}"$'\n'"${LITERAL_CLAUSE}"$'\n'"${call_clauses}" "${files[@]}"

    local importers=()
    for path in "${files[@]}"; do
        [[ "$path" == "$entry" ]] && continue
        importers+=("$path")
    done
    if [[ "${#importers[@]}" -gt 0 ]]; then
        run_clauses "$lang" "$import_clauses" "${importers[@]}"
    fi
}

scan py "${SCAN_ROOT}/temper-py/temper" "$PY_CLAUSES" "$PY_CALL_CLAUSES" "$PY_IMPORT_CLAUSES" \
    "${SCAN_ROOT}/temper-py/temper/__init__.py" \
    -- '*.py' '*.pyi' \
    -- "${SCAN_ROOT}/temper-py/temper/generated"
scan rb "${SCAN_ROOT}/temper-rb/lib" "$RB_CLAUSES" "$RB_CALL_CLAUSES" "$RB_IMPORT_CLAUSES" \
    "${SCAN_ROOT}/temper-rb/lib/temper.rb" \
    -- '*.rb' \
    -- "${SCAN_ROOT}/temper-rb/lib/temper/generated" "${SCAN_ROOT}/temper-rb/lib/temper/generated.rb"
scan ts "${SCAN_ROOT}/temper-ts/src" "$TS_CLAUSES" "$TS_CALL_CLAUSES" "$TS_IMPORT_CLAUSES" \
    "${SCAN_ROOT}/temper-ts/src/index.ts" \
    -- '*.ts' '*.mts' '*.cts' '*.tsx' \
    -- "${SCAN_ROOT}/temper-ts/src/generated"

if [[ -n "$hits" ]]; then
    cat >&2 <<'MSG'
audit-sdk-env-reads: FAIL — an SDK's own source reaches for the process environment.

The SDKs take their credential from the caller: a variable set for another process must not change
what a client sends. The one exception per SDK is its opt-in environment helper, which the caller
calls; no other SDK file reads the environment, only the package entry point imports the helper to
re-export it, and no SDK file calls it. Remove the import, the read or the call; if a setting must
be configurable, take it as an argument and let the caller read its own environment.

MSG
    printf '%s' "$hits" >&2
    fail=1
fi

if [[ "$fail" -ne 0 ]]; then
    exit 1
fi
echo "audit-sdk-env-reads: OK — no SDK source outside the opt-in helpers reads the environment."
