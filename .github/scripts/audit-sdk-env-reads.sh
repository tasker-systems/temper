#!/usr/bin/env bash
# audit-sdk-env-reads.sh — the SDKs' own source never reads the process environment.
#
# WHY THIS EXISTS
# ---------------
# temper-py, temper-rb and temper-ts take their credential from the caller: a BearerToken, a
# ClientCredentials, or Ambient for a host whose egress proxy attaches the token. None of them reads
# TEMPER_AUTH, which is the CLI's switch, because an SDK that chose a credential from the
# environment would let a variable set for some other process quietly turn a BearerToken client
# into one that sends no Authorization header — and behind an egress proxy that request runs as the
# proxy's identity. The steward's history is the cost of precedence discovered from the environment:
# its schedules and its MCP connection picked different credentials from the same variables.
#
# Each library has a call-time test that sets TEMPER_AUTH=ambient and checks a BearerToken client
# still sends its bearer. Those cannot see a read at module load, or at configure time, or one taken
# before the test set the variable. This reads the source instead.
#
# WHAT IT FORBIDS — keyed on the import or the identifier, not on one spelling of the read
#   py: importing os, posix or nt at all (`import os`, `import os.path`, `import sys, os`,
#       `from os import ...` on one line or several), __import__ or import_module of one of them,
#       importing dotenv, any `os.environ`, `os.environb`, `os.getenv` or `os.putenv`, and a
#       call to `getenv(` however it arrived. The hand-written package imports none of these.
#   rb: the ENV constant, as a word (`ENV.fetch`, `ENV[...]`, `const_get(:ENV)`).
#   ts: `process` followed by `.`, `?.` or `[`; `= process`; an import or require of
#       "process" or "node:process"; import.meta.env, Deno.env and Bun.env.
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
process import	(from[[:space:]]*|require[[:space:]]*\([[:space:]]*)["'](node:)?process["']
import.meta.env	\bimport\.meta\.env\b
Deno.env	\bDeno\.env\b
Bun.env	\bBun\.env\b
EOF
LITERAL_CLAUSE="TEMPER_AUTH literal	[\"'\`]TEMPER_AUTH[\"'\`]"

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

# scan LANG TREE CLAUSES -- NAME_PATTERNS... -- EXCLUDED_PATHS...
scan() {
    local lang="$1" tree="$2" clauses="$3"
    shift 3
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
        files+=("$path")
    done < <(find "${find_args[@]}" | sort)

    if [[ "${#files[@]}" -eq 0 ]]; then
        echo "audit-sdk-env-reads: FAIL — ${tree} holds no source files matching ${names[*]}." >&2
        echo "  A scan of nothing passes while asserting nothing; the sources moved or changed extension." >&2
        fail=1
        return
    fi

    local clause re found
    while IFS=$'\t' read -r clause re; do
        [[ -n "$clause" ]] || continue
        found="$( (grep -nHE -e "$re" -- "${files[@]}" || true) | drop_comments "$lang" )"
        if [[ -n "$found" ]]; then
            hits="${hits}[${clause}]"$'\n'"${found}"$'\n'
        fi
    done <<< "${clauses}"$'\n'"${LITERAL_CLAUSE}"
}

scan py "${SCAN_ROOT}/temper-py/temper" "$PY_CLAUSES" \
    -- '*.py' '*.pyi' \
    -- "${SCAN_ROOT}/temper-py/temper/generated"
scan rb "${SCAN_ROOT}/temper-rb/lib" "$RB_CLAUSES" \
    -- '*.rb' \
    -- "${SCAN_ROOT}/temper-rb/lib/temper/generated" "${SCAN_ROOT}/temper-rb/lib/temper/generated.rb"
scan ts "${SCAN_ROOT}/temper-ts/src" "$TS_CLAUSES" \
    -- '*.ts' '*.mts' '*.cts' '*.tsx' \
    -- "${SCAN_ROOT}/temper-ts/src/generated"

if [[ -n "$hits" ]]; then
    cat >&2 <<'MSG'
audit-sdk-env-reads: FAIL — an SDK's own source reaches for the process environment.

The SDKs take their credential from the caller and never from the environment: a variable set for
another process must not change what a client sends. TEMPER_AUTH is the CLI's switch, and an SDK
caller selects Ambient by passing it. Remove the import or the read; if a setting must be
configurable, take it as an argument and let the caller read its own environment.

MSG
    printf '%s' "$hits" >&2
    fail=1
fi

if [[ "$fail" -ne 0 ]]; then
    exit 1
fi
echo "audit-sdk-env-reads: OK — temper-py, temper-rb and temper-ts source reaches for no environment variable."
