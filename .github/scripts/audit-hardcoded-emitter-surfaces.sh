#!/usr/bin/env bash
# audit-hardcoded-emitter-surfaces.sh — a shrink-only ratchet on production calls that pass a
# hard-coded surface to `temper_substrate::writes::resolve_emitter`.
#
# WHY THIS EXISTS
# ---------------
# `resolve_emitter(executor, profile, surface)` picks the emitter entity "<handle>@<surface>" that
# the ledger names as an act's actor. When the call spells the surface as a literal, as
# `resolve_emitter(pool, caller, "web")` does, every act through that door is recorded as @web,
# even when it came from the CLI or MCP. The fix (a typed Surface carried in an act envelope, with
# resolve_emitter taking a Surface instead of &str) makes the literal impossible to write. When it
# lands this gate has nothing left to count, and is retired with it. Until then the count may only
# fall: CI fails when a hard-coded site appears, and when the recorded baseline is raised.
#
# WHAT IT MATCHES
# ---------------
# Rust under crates/*/src and api/**/*.rs (the Vercel entry points). The braced body of each
# test-gated inline MODULE (#[cfg(test)] or #[cfg(all(… test …))] directly above a mod) is
# skipped and the file read on past it; a file that is wholly test code by an out-of-line test
# gate is skipped (out-of-line-test-modules.sh). A tokenizer skips comments (//, ///, //!,
# /* … */), string contents and char literals ('"', ')', '\u{…}'), finds each call
# `resolve_emitter(` (any path prefix; `fn resolve_emitter(` is the definition, not a call), and
# reads its whole argument list, across lines, to the matching ")". Inside the arguments it
# counts, at any nesting depth:
#   * every string literal ("web", r"web", r#"web"#), recorded by its contents;
#   * every path `Surface::<Variant>` (`Surface::ApiHttp.marker()` is "web" by another spelling).
# So `if x { "web" } else { "cli" }` passed as the surface counts twice.
#
# WHAT IT WOULD MISS (declared, not covered)
# ------------------------------------------
#   * A surface hard-coded through a variable, a const or a static: `let s = "web";` or
#     `const WEB: &str = "web";`, then `resolve_emitter(pool, caller, s)`. Only the call's own
#     argument text is read.
#   * A wrapper that takes the surface as a parameter and is itself called with "web": the
#     wrapper's resolve_emitter call passes a parameter, and the wrapper's call is not read.
#   * A call through a renamed import (`use … resolve_emitter as re;`) or a macro.
#   * Nested block comments, and a `resolve_emitter` whose "(" is on the next line.
#   * A swap: one hard-coded site removed and another added in the same change leaves the counts
#     unchanged and passes, whether both sites are in one file or the swap crosses files (each
#     file's row updated, the surface total the same). It counts sites; it does not track them.
#   * Integration tests (crates/*/tests), tests/, examples and benches: not production.
# It over-counts in one place: a literal fed to the executor or profile argument counts although
# it is no surface. There is none today; it would fail closed.
#
# THE BASELINE, and why it can only shrink
# ----------------------------------------
# emitter-surface-ratchet.tsv pins, per file and surface, the count of hard-coded sites. The scan
# must equal it: a rise or a new (file, surface) pair fails, and so does a fall, until the
# baseline is lowered in the same change, so the recorded number stays the true one. The baseline
# itself is compared with the base revision's copy BY SURFACE TOTAL: the total for no surface may
# rise and no surface may be added, so a change cannot admit a new site by raising the number it
# is checked against, while a site moved between files (a split, a rename) still passes.
#
# The base, in order: $RATCHET_BASE; else $GITHUB_BASE_SHA (the workflow step sets it on a
# pull_request and a merge_group); else, outside CI, the merge-base with origin/main.
# RATCHET_BASE=none skips the base half (fixtures with no history). Fail-closed cases:
#   * a CI run whose GITHUB_EVENT_NAME is pull_request or merge_group with no base: exit 2 (the
#     step lost its env). A CI push has no base, and that half passes with a note;
#   * a base revision that does not resolve: exit 2 in CI, a warning outside it;
#   * a base whose baseline exists in its tree but whose content cannot be read (a blobless clone
#     that cannot fetch the blob): exit 2. Existence is read from the tree, never from the blob;
#   * a base that carries this gate but no baseline: fail. Only a base without the gate itself
#     (the change that introduces it) passes with no baseline to compare.
#
# USAGE
#   .github/scripts/audit-hardcoded-emitter-surfaces.sh           # check (CI mode)
#   .github/scripts/audit-hardcoded-emitter-surfaces.sh --list    # print each site, then check
#   UPDATE_BASELINE=1 .github/scripts/audit-hardcoded-emitter-surfaces.sh   # rewrite the baseline;
#                                                     # the base half still refuses a raise
# SCAN_ROOT (default: the repository root) points it at a fixture tree.
#
# Bash 3.2 compatible (macOS default): no assoc arrays, no mapfile. POSIX awk.

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
SCAN_ROOT="${SCAN_ROOT:-$(cd "${SCRIPT_DIR}/../.." && pwd)}"
cd "$SCAN_ROOT"
BASELINE_REL=".github/scripts/emitter-surface-ratchet.tsv"
SELF_REL=".github/scripts/audit-hardcoded-emitter-surfaces.sh"
NAME="audit-hardcoded-emitter-surfaces"

LIST=0
if [ "${1:-}" = "--list" ]; then
    LIST=1
fi

# shellcheck source=out-of-line-test-modules.sh
source "$SCRIPT_DIR/out-of-line-test-modules.sh"

TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT

if [ ! -d crates ]; then
    echo "$NAME: FAIL — no crates/ under ${SCAN_ROOT}; the scan has lost its target." >&2
    exit 1
fi

# The needle must still name a function. If resolve_emitter is renamed or retyped away, this gate
# would watch a name nothing calls and pass forever.
if ! grep -rqE --include='*.rs' 'fn[[:space:]]+resolve_emitter[[:space:]]*[<(]' crates; then
    echo "$NAME: FAIL — no 'fn resolve_emitter' under crates/; the scan's needle resolves to nothing." >&2
    echo "  If the typed Surface replaced it, retire this gate in the same change." >&2
    exit 1
fi

# Candidate files: production src that names the needle at all. A file that never names it cannot
# hold a call, so the tokenizer reads only these.
out_of_line_test_files crates > "$TMP/skipped"
{
    find crates -path '*/src/*' -name '*.rs' -not -path '*/target/*' -print 2>/dev/null
    if [ -d api ]; then find api -name '*.rs' -print 2>/dev/null; fi
} | LC_ALL=C sort > "$TMP/all"
if [ ! -s "$TMP/all" ]; then
    echo "$NAME: FAIL — no .rs files under crates/*/src; the scan matched nothing." >&2
    exit 1
fi
: > "$TMP/hits"
while IFS= read -r f; do
    if grep -qxF -- "$f" "$TMP/skipped"; then continue; fi
    grep -q 'resolve_emitter' "$f" || continue
    awk -v f="$f" '
        function opener(l) {
            return l ~ /^[[:space:]]*#\[cfg\(test\)\]/ ||
                (l ~ /^[[:space:]]*#\[cfg\(all\(/ && l ~ /[(,[:space:]]test[),[:space:]]/ && l !~ /any\(/ && l !~ /not\(/)
        }
        function hashes(k,   s) { s = ""; while (k-- > 0) s = s "#"; return s }
        function ident(ch) { return ch ~ /[A-Za-z0-9_]/ }
        function emit(s) { printf "%s\t%s\t%d\n", f, s, NR }
        BEGIN { instr = 0; rawh = -1; inblk = 0; cap = 0; depth = 0; pending = 0; skip = 0; sd = 0; q = sprintf("%c", 39) }
        {
            line = $0
            if (!instr && !inblk && !cap && !skip) {
                if (pending && (line ~ /^[[:space:]]*$/ || line ~ /^[[:space:]]*#\[/ || line ~ /^[[:space:]]*\/\//)) next
                # A test-gated inline module: skip its braced body, then read on. A gated mod NAME;
                # (a ";" and no "{" once a trailing comment is cut) declares a file that
                # out_of_line_test_files already skips, so nothing is skipped here.
                if (pending && line ~ /^[[:space:]]*(pub(\([^)]*\))?[[:space:]]+)?mod[[:space:]]/) {
                    decl = line; sub(/\/\/.*/, "", decl)
                    if (decl ~ /\{/ || decl !~ /;/) { skip = 1; sd = 0 }
                }
                pending = skip ? 0 : opener(line)
                if (pending) next
            }
            n = length(line); i = 1
            while (i <= n) {
                c = substr(line, i, 1)
                if (inblk) {
                    if (substr(line, i, 2) == "*/") { inblk = 0; i += 2 } else i++
                    continue
                }
                if (instr) {
                    if (rawh < 0) {
                        if (c == "\\") { lit = lit substr(line, i, 2); i += 2; continue }
                        if (c == "\"") { instr = 0; if (cap) emit(lit); i++; continue }
                    } else if (c == "\"" && substr(line, i + 1, rawh) == hashes(rawh)) {
                        instr = 0; if (cap) emit(lit); i += 1 + rawh; continue
                    }
                    lit = lit c; i++; continue
                }
                two = substr(line, i, 2)
                if (two == "//") break
                if (two == "/*") { inblk = 1; i += 2; continue }
                # A char literal (one char, a backslash escape, or a unicode escape between two
                # apostrophes) is skipped whole: a double quote in one must not open a string, and a
                # bracket in one must not end an argument list. A lifetime never closes its
                # apostrophe one character later, so it is not matched.
                if (c == q) {
                    if (substr(line, i, 2) == q "\\" && match(substr(line, i), /^.\\u\{[0-9A-Fa-f]+\}./) && substr(line, i + RLENGTH - 1, 1) == q) { i += RLENGTH; continue }
                    if (substr(line, i, 2) == q "\\" && substr(line, i + 3, 1) == q) { i += 4; continue }
                    if (substr(line, i + 1, 1) != "\\" && substr(line, i + 2, 1) == q) { i += 3; continue }
                }
                prev = (i > 1) ? substr(line, i - 1, 1) : ""
                if (c == "r" && match(substr(line, i), /^r#*"/) &&
                    (!ident(prev) || (prev == "b" && (i < 3 || !ident(substr(line, i - 2, 1)))))) {
                    rawh = RLENGTH - 2; instr = 1; lit = ""; i += RLENGTH; continue
                }
                if (c == "\"") { instr = 1; rawh = -1; lit = ""; i++; continue }
                if (skip) {
                    if (c == "{") sd++
                    else if (c == "}") { sd--; if (sd == 0) skip = 0 }
                    i++; continue
                }
                if (cap) {
                    if (c == "(" || c == "[" || c == "{") depth++
                    else if (c == ")" || c == "]" || c == "}") { depth--; if (depth == 0) cap = 0 }
                    else if (c == "S" && !ident(prev) && match(substr(line, i), /^Surface::[A-Z][A-Za-z0-9_]*/)) {
                        emit(substr(line, i, RLENGTH)); i += RLENGTH; continue
                    }
                    i++; continue
                }
                if (c == "r" && !ident(prev) && match(substr(line, i), /^resolve_emitter[[:space:]]*\(/) &&
                    substr(line, 1, i - 1) !~ /fn[[:space:]]+$/) {
                    cap = 1; depth = 1; i += RLENGTH; continue
                }
                i++
            }
        }
        END { if (instr || inblk || cap || skip) printf "SCAN-ERROR\t%s\n", f }
    ' "$f" >> "$TMP/hits" || printf 'SCAN-ERROR\t%s\n' "$f" >> "$TMP/hits"
done < "$TMP/all"

# A file the tokenizer could not close (an unterminated string, comment, call or skipped test
# module) FAILS the scan,
# never shrinks it: everything after the desync is a site this gate stopped seeing.
if grep -q '^SCAN-ERROR' "$TMP/hits"; then
    echo "$NAME: FAIL — the scan lost its place (unterminated string, comment, call or test module) in:" >&2
    grep '^SCAN-ERROR' "$TMP/hits" | cut -f2 | sed 's/^/  /' >&2
    exit 1
fi

if [ "$LIST" -eq 1 ]; then
    awk -F'\t' '{ printf "%s:%s: %s\n", $1, $3, $2 }' "$TMP/hits"
fi

# path<TAB>surface<TAB>count
awk -F'\t' '{ n[$1 "\t" $2]++ } END { for (k in n) printf "%s\t%d\n", k, n[k] }' "$TMP/hits" \
    | LC_ALL=C sort > "$TMP/current"

if [ "${UPDATE_BASELINE:-0}" = "1" ]; then
    mkdir -p "$(dirname "$BASELINE_REL")"
    {
        echo "# Production resolve_emitter calls that pass a hard-coded surface, pinned per file and surface."
        echo "# Written by: UPDATE_BASELINE=1 .github/scripts/audit-hardcoded-emitter-surfaces.sh"
        echo "# A count may fall, never rise; CI also refuses a raise against the base revision's copy."
        cat "$TMP/current"
    } > "$BASELINE_REL"
    echo "$NAME: wrote $(wc -l < "$TMP/current" | tr -d ' ') row(s) to ${BASELINE_REL}"
fi

if [ ! -f "$BASELINE_REL" ]; then
    echo "$NAME: FAIL — baseline not found: ${BASELINE_REL}" >&2
    exit 1
fi

strip() { grep -v '^#' | grep -v '^[[:space:]]*$' | LC_ALL=C sort || true; }
# validate FILE — print each row that is not "path<TAB>surface<TAB>positive integer", and each
# (path, surface) key listed twice; exit 1 if any. A per-file comparison keeps one row per key and
# a sum keeps them all, so a duplicate or a negative row would let the two disagree.
validate() {
    awk -F'\t' '
        NF != 3 || $3 !~ /^[1-9][0-9]*$/ { printf "  not path<TAB>surface<TAB>positive count: %s\n", $0; bad = 1; next }
        ($1 "\t" $2) in seen { printf "  listed twice: %s  \"%s\"\n", $1, $2; bad = 1 }
        { seen[$1 "\t" $2] = 1 }
        END { exit bad }
    ' "$1"
}
strip < "$BASELINE_REL" > "$TMP/baseline"
if ! validate "$TMP/baseline" > "$TMP/invalid"; then
    echo "$NAME: FAIL — ${BASELINE_REL} has malformed rows:" >&2
    cat "$TMP/invalid" >&2
    echo "  Rewrite it with UPDATE_BASELINE=1 .github/scripts/audit-hardcoded-emitter-surfaces.sh" >&2
    exit 1
fi

# compare A B — "path<TAB>surface<TAB>a<TAB>b" for every key in either file; a missing side is 0.
compare() {
    awk -F'\t' '
        # FILENAME, not FNR == NR: an empty first file would make every row of the second read as A.
        FILENAME == ARGV[1] { a[$1 "\t" $2] = $3; k[$1 "\t" $2] = 1; next }
        { b[$1 "\t" $2] = $3; k[$1 "\t" $2] = 1 }
        END { for (x in k) printf "%s\t%d\t%d\n", x, a[x] + 0, b[x] + 0 }
    ' "$1" "$2" | LC_ALL=C sort
}

FAILED=0
compare "$TMP/current" "$TMP/baseline" > "$TMP/joined"
awk -F'\t' '$3 > $4 { printf "  %s  \"%s\": %d site(s), baseline %d\n", $1, $2, $3, $4 }' "$TMP/joined" > "$TMP/grew"
awk -F'\t' '$3 < $4 { printf "  %s  \"%s\": %d site(s), baseline %d\n", $1, $2, $3, $4 }' "$TMP/joined" > "$TMP/fell"

if [ -s "$TMP/grew" ]; then
    FAILED=1
    {
        echo "$NAME: FAIL — a resolve_emitter call hard-codes its surface beyond the baseline:"
        cat "$TMP/grew"
        echo ""
        echo "A hard-coded surface records every act through this door under that surface, whichever"
        echo "surface the act really came through. Pass the request's own surface (the Surface the"
        echo "caller resolved, as its .marker()) instead. The baseline cannot be raised to admit it."
        echo "Run with --list to see each site."
    } >&2
fi
if [ -s "$TMP/fell" ]; then
    FAILED=1
    {
        echo "$NAME: FAIL — hard-coded surfaces fell below the baseline — good; record it:"
        cat "$TMP/fell"
        echo ""
        echo "Lower the baseline in the same change so the pinned count stays the true one:"
        echo "  UPDATE_BASELINE=1 .github/scripts/audit-hardcoded-emitter-surfaces.sh"
    } >&2
fi

# ── the base half: the baseline itself may only shrink, by surface total ───────────────────────
# totals FILE — "surface<TAB>count" summed over files.
totals() { awk -F'\t' '{ n[$2] += $3 } END { for (s in n) printf "%s\t%d\n", s, n[s] }' "$1" | LC_ALL=C sort; }

BASE="${RATCHET_BASE:-${GITHUB_BASE_SHA:-}}"
BASE_NOTE=""
if [ "$BASE" = "none" ]; then
    BASE_NOTE="base half skipped (RATCHET_BASE=none)"
    BASE=""
elif [ -z "$BASE" ]; then
    if [ -n "${GITHUB_ACTIONS:-}" ]; then
        case "${GITHUB_EVENT_NAME:-}" in
            pull_request | pull_request_target | merge_group)
                echo "$NAME: FAIL — a ${GITHUB_EVENT_NAME} run with no base revision; the step must set" >&2
                echo "  GITHUB_BASE_SHA, or a raised baseline would pass unseen." >&2
                exit 2
                ;;
        esac
        BASE_NOTE="no base revision (a ${GITHUB_EVENT_NAME:-push}, not a PR or queue run): baseline not compared"
    else
        BASE="$(git merge-base origin/main HEAD 2>/dev/null || true)"
        if [ -z "$BASE" ]; then
            echo "$NAME: WARNING: no merge-base with origin/main; a raised baseline is NOT checked." >&2
            BASE_NOTE="base unresolved: baseline not compared"
        fi
    fi
fi
if [ -n "$BASE" ]; then
    if ! git rev-parse --verify --quiet "${BASE}^{commit}" > /dev/null 2>&1; then
        if [ -n "${GITHUB_ACTIONS:-}" ]; then
            echo "$NAME: FAIL — cannot resolve the base revision '${BASE}'; the workflow must fetch it." >&2
            exit 2
        fi
        echo "$NAME: WARNING: cannot resolve '${BASE}'; a raised baseline is NOT checked." >&2
        BASE_NOTE="base unresolved: baseline not compared"
    # Existence from the tree alone: in a blobless clone, cat-file -e on a blob that cannot be
    # fetched reads exactly like a file that does not exist.
    elif ! git rev-parse --verify --quiet "${BASE}:${BASELINE_REL}" > /dev/null 2>&1; then
        if git rev-parse --verify --quiet "${BASE}:${SELF_REL}" > /dev/null 2>&1; then
            FAILED=1
            echo "$NAME: FAIL — the base carries this gate but no ${BASELINE_REL}; nothing to shrink from." >&2
        else
            BASE_NOTE="the base has neither this gate nor its baseline: this change introduces them"
        fi
    elif ! git show "${BASE}:${BASELINE_REL}" > "$TMP/base_raw" 2> "$TMP/base_err"; then
        echo "$NAME: FAIL — the base's ${BASELINE_REL} exists but could not be read:" >&2
        sed 's/^/  /' "$TMP/base_err" >&2
        echo "  (a blobless clone that cannot fetch it reads here, never as an absent baseline)" >&2
        exit 2
    else
        strip < "$TMP/base_raw" > "$TMP/base_baseline"
        if ! validate "$TMP/base_baseline" > "$TMP/base_invalid"; then
            echo "$NAME: FAIL — the base's ${BASELINE_REL} has malformed rows; nothing sound to shrink from:" >&2
            cat "$TMP/base_invalid" >&2
            exit 2
        fi
        # Head totals from the scan, not the baseline: the scan is what the code holds, and the
        # baseline is only trusted once the per-file check above has matched it to the scan.
        totals "$TMP/current" > "$TMP/head_totals"
        totals "$TMP/base_baseline" > "$TMP/base_totals"
        awk -F'\t' '
            FILENAME == ARGV[1] { h[$1] = $2; k[$1] = 1; next }
            { b[$1] = $2; k[$1] = 1 }
            END { for (s in k) if (h[s] + 0 > b[s] + 0) printf "  \"%s\": baseline total %d, base total %d\n", s, h[s], b[s] }
        ' "$TMP/head_totals" "$TMP/base_totals" | LC_ALL=C sort > "$TMP/raised"
        if [ -s "$TMP/raised" ]; then
            FAILED=1
            {
                echo "$NAME: FAIL — the baseline was raised above the base revision's copy:"
                cat "$TMP/raised"
                echo ""
                echo "The baseline can only shrink. A raise admits a new hard-coded surface; pass the"
                echo "request's own surface instead. (A site moved between files keeps its total.)"
            } >&2
        fi
        BASE_NOTE="baseline totals no higher than the base's"
    fi
fi

if [ "$FAILED" -ne 0 ]; then
    exit 1
fi

TOTAL="$(awk -F'\t' '{ s += $3 } END { print s + 0 }' "$TMP/current")"
echo "$NAME: OK — ${TOTAL} hard-coded surface(s) at resolve_emitter, equal to the baseline; ${BASE_NOTE}."
