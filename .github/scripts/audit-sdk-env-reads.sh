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
# before the test set the variable. This reads the source instead, so it sees every one of them.
#
# WHAT COUNTS AS A READ
#   py: os.environ, os.environb, os.getenv, os.putenv; getenv( however imported; "from os import"
#       naming environ or getenv.
#   rb: the ENV constant, as a word.
#   ts: process.env, import.meta.env, Deno.env, Bun.env.
#   any: TEMPER_AUTH inside a string literal, quoted on both sides ("TEMPER_AUTH", 'TEMPER_AUTH',
#       `TEMPER_AUTH`). Prose such as `TEMPER_AUTH=ambient` in a comment does not match.
#
# SCOPE: clients/temper-py/temper, clients/temper-rb/lib and clients/temper-ts/src, with every
# directory named `generated` excluded: generated code is not edited by hand, and is regenerated
# from openapi.json. A tree that is missing FAILS, because a scan of nothing passes while asserting
# nothing.
#
# NOT CHECKED
#   - indirection: getattr(os, "environ"), globalThis["process"], Object.send(:const_get, :ENV).
#   - what a dependency reads (urllib3 honours proxy variables; so does Faraday).
#   - tests, which may set the environment to prove the libraries ignore it.
# Comments are not stripped: a comment that names one of the readers above trips this. Reword it.
#
# USAGE
#   bash .github/scripts/audit-sdk-env-reads.sh
#
# SCAN_ROOT points the audit at a fixture tree in place of clients/ (see
# test-audit-sdk-env-reads.sh).

set -euo pipefail
cd "$(git rev-parse --show-toplevel)"

SCAN_ROOT="${SCAN_ROOT:-clients}"

PY_READS='\bos\.(environ|environb|getenv|putenv)\b|\bgetenv[[:space:]]*\(|\bfrom[[:space:]]+os[[:space:]]+import\b.*\b(environ|getenv)\b'
RB_READS='\bENV\b'
TS_READS='\bprocess\.env\b|\bimport\.meta\.env\b|\bDeno\.env\b|\bBun\.env\b'
LITERAL="[\"'\`]TEMPER_AUTH[\"'\`]"

fail=0
hits=""

# scan TREE INCLUDE PATTERN
scan() {
    local tree="$1" include="$2" pattern="$3" found
    if [[ ! -d "$tree" ]]; then
        echo "audit-sdk-env-reads: FAIL — ${tree} is not a directory." >&2
        echo "  A scan of nothing passes while asserting nothing; a library moved or SCAN_ROOT is wrong." >&2
        fail=1
        return
    fi
    found="$(grep -rnE --include="$include" --exclude-dir=generated -e "$pattern" -e "$LITERAL" "$tree" || true)"
    if [[ -n "$found" ]]; then
        hits="${hits}${found}"$'\n'
    fi
}

scan "${SCAN_ROOT}/temper-py/temper" '*.py' "$PY_READS"
scan "${SCAN_ROOT}/temper-rb/lib" '*.rb' "$RB_READS"
scan "${SCAN_ROOT}/temper-ts/src" '*.ts' "$TS_READS"

if [[ -n "$hits" ]]; then
    cat >&2 <<'MSG'
audit-sdk-env-reads: FAIL — an SDK's own source reads the process environment.

The SDKs take their credential from the caller and never from the environment: a variable set for
another process must not change what a client sends. TEMPER_AUTH is the CLI's switch, and an SDK
caller selects Ambient by passing it. Remove the read; if a setting must be configurable, take it
as an argument and let the caller read its own environment.

MSG
    printf '%s' "$hits" >&2
    fail=1
fi

if [[ "$fail" -ne 0 ]]; then
    exit 1
fi
echo "audit-sdk-env-reads: OK — temper-py, temper-rb and temper-ts source reads no environment variable."
