#!/usr/bin/env bash
# .github/scripts/test-audit-hardcoded-emitter-surfaces.sh
#
# Test harness for audit-hardcoded-emitter-surfaces.sh, the shrink-only ratchet on production
# resolve_emitter calls that hard-code their surface. Each red case breaks one of the gate's
# claims on a fixture that keeps the rest; each green case pins a boundary of its field of view,
# so its silence is never broader than its header says.
#
#   RED   (a) one more "web" site in a baselined file (the bite: the count is pinned, not the path)
#   RED   (b) a site in a file the baseline does not list
#   RED   (c) a rustfmt-split call, its surface three lines below resolve_emitter(
#   RED   (d) a surface other than "web" ("cli"), and a raw-string one (r#"mcp"#)
#   RED   (e) Surface::ApiHttp.marker() passed directly ("web" by another spelling)
#   RED   (f) literals nested in an if-expression argument
#   RED   (g) a site removed without lowering the baseline
#   RED   (h) the baseline raised above the base revision's copy, the scan matching it
#   RED   (i) the needle gone: no fn resolve_emitter anywhere
#   RED   (j) an unterminated string fails the scan rather than shrinking it
#   RED   (r) a site AFTER an inline test module (only the module's body is skipped)
#   RED   (s) a blobless clone that cannot fetch the base's baseline: exit 2, not "no baseline"
#   RED   (t) a site after a test-gated `mod tests; // comment` declaration
#   RED   (u) a ')' char literal inside the arguments does not end the argument read
#   RED   (v) a site after a '"' char literal, and (w) after a '\"' one
#   RED   (y) a net-new site admitted by raising another file's row (base half, by total)
#   RED   (aa) a CI pull_request run and (ab) a merge_group run with no base: exit 2
#   RED   (ad) an unresolvable base in CI: exit 2
#   RED   (ae) a base that carries the gate but no baseline
#   RED   (ag) a site in api/*.rs
#   RED   (ah) a negative row beside a duplicate key that would admit a net new site, (ai) a key
#         listed twice, (aj) a zero count: the baseline is refused as malformed
#   RED   (ak) a site after a '\u{…}' char literal, counted once
#   GREEN (x) a definition fn resolve_emitter( is not read as a call
#   GREEN (z) a site moved between files, the baseline updated per file
#   GREEN (ac) a CI push with no base, noted
#   GREEN (af) a base with neither the gate nor a baseline (the introducing change)
#   WIRED the gate and harness run in quality-gate.yml, the gate step with GITHUB_BASE_SHA
#   GREEN (k) a surface passed through a variable or a const (declared miss)
#   GREEN (l) a comment, a doc comment and a string naming the call
#   GREEN (m) a call inside an inline #[cfg(test)] mod, and in an out-of-line test module file
#   GREEN (n) a call under crates/*/tests
#   GREEN (o) a raw SQL string with embedded quotes ahead of a baselined site (no desync)
#   GREEN (p) the baseline lowered below the base's copy with the site removed (a shrink)
#   GREEN (q) no sites and an empty baseline (the goal state)
#
#   bash .github/scripts/test-audit-hardcoded-emitter-surfaces.sh

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
AUDIT="${SCRIPT_DIR}/audit-hardcoded-emitter-surfaces.sh"
REPO_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"
PASS=0
FAIL=0

WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

BASELINE_REL=".github/scripts/emitter-surface-ratchet.tsv"

# tree NAME — a fixture root holding the needle's definition and one baselined production site,
# committed to its own git history so the base half has a base. Prints its path.
tree() {
    local root="$WORK/$1"
    mkdir -p "$root/crates/substrate/src" "$root/crates/svc/src" "$root/.github/scripts"
    cat > "$root/crates/substrate/src/writes.rs" <<'RS'
pub async fn resolve_emitter(executor: E, profile: ProfileId, surface: &str) -> Result<EntityId> {
    todo!()
}
RS
    cat > "$root/crates/svc/src/lib.rs" <<'RS'
pub async fn add_member(pool: &PgPool, caller: ProfileId) -> Result<()> {
    let emitter = temper_substrate::writes::resolve_emitter(pool, caller, "web")
        .await?;
    Ok(())
}
RS
    printf '# baseline\ncrates/svc/src/lib.rs\tweb\t1\n' > "$root/$BASELINE_REL"
    git -C "$root" init -q
    git -C "$root" -c user.email=t@t -c user.name=t add -A
    git -C "$root" -c user.email=t@t -c user.name=t commit -qm base
    printf '%s' "$root"
}

# append ROOT RELPATH — append stdin to ROOT/RELPATH.
append() { mkdir -p "$(dirname "$1/$2")"; cat >> "$1/$2"; }
# baseline ROOT — replace the fixture's baseline rows with stdin.
baseline() { mkdir -p "$(dirname "$1/$BASELINE_REL")"; { echo '# baseline'; cat; } > "$1/$BASELINE_REL"; }

# run_case NAME ROOT EXPECTED_EXIT [EXPECTED_SUBSTRING…]
# Every red case pins its reason with a substring: it asserts the gate failed FOR THE REASON THE
# FIXTURE CONSTRUCTED, not merely that it failed. The CI environment is cleared first, so a case
# run inside GitHub Actions sees only what it asks for; EXTRA_ENV (VAR=value words) is that ask,
# applied after the default RATCHET_BASE=HEAD so a case can override or empty it.
EXTRA_ENV=()
run_case() {
    local name="$1" root="$2" expected_exit="$3"; shift 3
    local output actual_exit=0
    output="$(cd "$root" && env -u GITHUB_ACTIONS -u GITHUB_BASE_SHA -u GITHUB_EVENT_NAME \
        SCAN_ROOT="$root" RATCHET_BASE=HEAD ${EXTRA_ENV[@]+"${EXTRA_ENV[@]}"} bash "$AUDIT" 2>&1)" || actual_exit=$?
    EXTRA_ENV=()
    if [[ "$actual_exit" != "$expected_exit" ]]; then
        echo "  FAIL  $name — expected exit $expected_exit, got $actual_exit"
        echo "$output" | sed 's/^/          /' | head -14
        FAIL=$((FAIL + 1)); return
    fi
    local substr
    for substr in "$@"; do
        if ! grep -qF -- "$substr" <<< "$output"; then
            echo "  FAIL  $name — exit $actual_exit was right, but output lacks: $substr"
            echo "$output" | sed 's/^/          /' | head -14
            FAIL=$((FAIL + 1)); return
        fi
    done
    echo "  ok    $name"
    PASS=$((PASS + 1))
}

GREW='hard-codes its surface beyond the baseline'
FELL='fell below the baseline'
RAISED='baseline was raised above the base'
OK='audit-hardcoded-emitter-surfaces: OK'

echo "test-audit-hardcoded-emitter-surfaces"

# ── the controls ────────────────────────────────────────────────────────────────────────────────
real_out="" ; real_exit=0
real_out="$(env -u GITHUB_ACTIONS -u GITHUB_BASE_SHA -u GITHUB_EVENT_NAME RATCHET_BASE=none bash "$AUDIT" 2>&1)" || real_exit=$?
if [[ "$real_exit" == 0 ]] && grep -qF "$OK" <<< "$real_out"; then
    echo "  ok    real tree passes"; PASS=$((PASS + 1))
else
    echo "  FAIL  real tree passes — exit $real_exit"; echo "$real_out" | sed 's/^/          /' | head -14
    FAIL=$((FAIL + 1))
fi

F="$(tree control)"
run_case "unedited fixture passes, comparing against its base" "$F" 0 "$OK" "no higher than the base"

# ── (a) the bite: one more "web" site in a baselined file ─────────────────────────────────────
F="$(tree a)"
append "$F" crates/svc/src/lib.rs <<'RS'
pub async fn remove_member(pool: &PgPool, caller: ProfileId) -> Result<()> {
    let emitter = temper_substrate::writes::resolve_emitter(pool, caller, "web").await?;
    Ok(())
}
RS
run_case "(a) a second \"web\" site in a baselined file reds" "$F" 1 "$GREW" 'crates/svc/src/lib.rs  "web": 2 site(s), baseline 1'

# ── (b) a site in an unlisted file ──────────────────────────────────────────────────────────────
F="$(tree b)"
append "$F" crates/svc/src/widget.rs <<'RS'
pub async fn f(pool: &PgPool, caller: ProfileId) { let _ = writes::resolve_emitter(pool, caller, "web").await; }
RS
run_case "(b) a site in an unlisted file reds" "$F" 1 "$GREW" 'crates/svc/src/widget.rs  "web": 1 site(s), baseline 0'

# ── (c) a rustfmt-split call ────────────────────────────────────────────────────────────────────
F="$(tree c)"
append "$F" crates/svc/src/split.rs <<'RS'
pub async fn f(conn: &mut PgConnection, actor: ProfileId) {
    let emitter =
        temper_substrate::writes::resolve_emitter(
            &mut *conn,
            actor,
            "web",
        )
        .await;
}
RS
run_case "(c) a call split over lines reds" "$F" 1 "$GREW" 'crates/svc/src/split.rs  "web"'

# ── (d) any other hard-coded surface ────────────────────────────────────────────────────────────
F="$(tree d)"
append "$F" crates/svc/src/other.rs <<'RS'
pub async fn f(pool: &PgPool, p: ProfileId) {
    let a = resolve_emitter(pool, p, "cli").await;
    let b = resolve_emitter(pool, p, r#"mcp"#).await;
}
RS
run_case "(d) \"cli\" and r#\"mcp\"# red, each by its name" "$F" 1 "$GREW" '"cli": 1 site(s)' '"mcp": 1 site(s)'

# ── (e) Surface::<Variant> passed directly ─────────────────────────────────────────────────────
F="$(tree e)"
append "$F" crates/svc/src/typed.rs <<'RS'
pub async fn f(pool: &PgPool, p: ProfileId) {
    let e = resolve_emitter(pool, p, Surface::ApiHttp.marker()).await;
}
RS
run_case "(e) Surface::ApiHttp.marker() reds" "$F" 1 "$GREW" '"Surface::ApiHttp": 1 site(s)'

# ── (f) literals nested inside an argument expression ──────────────────────────────────────────
F="$(tree f)"
append "$F" crates/svc/src/nested.rs <<'RS'
pub async fn f(pool: &PgPool, p: ProfileId, cli: bool) {
    let e = resolve_emitter(pool, p, if cli { "cli" } else { "web" }).await;
}
RS
run_case "(f) literals in an if-expression argument red" "$F" 1 "$GREW" 'crates/svc/src/nested.rs  "cli"' 'crates/svc/src/nested.rs  "web"'

# ── (g) a site removed, baseline not lowered ───────────────────────────────────────────────────
F="$(tree g)"
cat > "$F/crates/svc/src/lib.rs" <<'RS'
pub async fn add_member(pool: &PgPool, caller: ProfileId, surface: Surface) -> Result<()> {
    let emitter = temper_substrate::writes::resolve_emitter(pool, caller, surface.marker()).await?;
    Ok(())
}
RS
run_case "(g) a fall without lowering the baseline reds" "$F" 1 "$FELL" 'crates/svc/src/lib.rs  "web": 0 site(s), baseline 1'

# ── (h) the baseline raised to admit a new site ────────────────────────────────────────────────
F="$(tree h)"
append "$F" crates/svc/src/lib.rs <<'RS'
pub async fn g(pool: &PgPool, caller: ProfileId) { let _ = resolve_emitter(pool, caller, "web").await; }
RS
printf 'crates/svc/src/lib.rs\tweb\t2\n' | baseline "$F"
run_case "(h) a baseline raised above the base's copy reds" "$F" 1 "$RAISED" '"web": baseline total 2, base total 1'

# ── (i) the needle gone ────────────────────────────────────────────────────────────────────────
F="$(tree i)"
sed 's/fn resolve_emitter/fn resolve_actor/' "$F/crates/substrate/src/writes.rs" > "$F/w" && mv "$F/w" "$F/crates/substrate/src/writes.rs"
run_case "(i) no fn resolve_emitter reds as a lost needle" "$F" 1 "needle resolves to nothing"

# ── (j) an unterminated string fails the scan ──────────────────────────────────────────────────
F="$(tree j)"
append "$F" crates/svc/src/broken.rs <<'RS'
const S: &str = "never closed;
pub async fn f(pool: &PgPool, p: ProfileId) { let _ = resolve_emitter(pool, p, "web").await; }
RS
run_case "(j) an unterminated string reds as a lost scan" "$F" 1 "the scan lost its place" "crates/svc/src/broken.rs"

# ── (k) declared miss: a variable or a const ───────────────────────────────────────────────────
F="$(tree k)"
append "$F" crates/svc/src/indirect.rs <<'RS'
const WEB: &str = "web";
pub async fn f(pool: &PgPool, p: ProfileId) {
    let s = "web";
    let a = resolve_emitter(pool, p, s).await;
    let b = resolve_emitter(pool, p, WEB).await;
}
RS
run_case "(k) a surface through a variable or const passes (declared miss)" "$F" 0 "$OK"

# ── (l) comments and strings naming the call ───────────────────────────────────────────────────
F="$(tree l)"
append "$F" crates/svc/src/mentions.rs <<'RS'
//! The direct binding passed (‘resolve_emitter(…, "mcp")‘) explicitly.
/// Used to call resolve_emitter(pool, caller, "web").
fn f() -> &'static str {
    // resolve_emitter(pool, caller, "web")
    /* resolve_emitter(pool, caller, "cli") */
    let q = '"';
    "resolve_emitter(pool, caller, \"web\") failed"
}
RS
run_case "(l) comments, a char literal and a string naming the call pass" "$F" 0 "$OK"

# ── (m) test modules in src ────────────────────────────────────────────────────────────────────
F="$(tree m)"
append "$F" crates/svc/src/lib.rs <<'RS'

#[cfg(test)]
mod tests;

#[cfg(all(test, feature = "test-db"))]
#[allow(clippy::unwrap_used)]
mod db_tests {
    async fn seed(pool: &PgPool, p: ProfileId) { let _ = resolve_emitter(pool, p, "web").await; }
}
RS
append "$F" crates/svc/src/tests.rs <<'RS'
async fn seed(pool: &PgPool, p: ProfileId) { let _ = resolve_emitter(pool, p, "cli").await; }
RS
run_case "(m) inline and out-of-line test modules pass" "$F" 0 "$OK"

# ── (n) integration tests ──────────────────────────────────────────────────────────────────────
F="$(tree n)"
append "$F" crates/svc/tests/it.rs <<'RS'
async fn seed(pool: &PgPool, p: ProfileId) { let _ = resolve_emitter(pool, p, "web").await; }
RS
run_case "(n) a call under crates/*/tests passes" "$F" 0 "$OK"

# ── (o) a raw SQL string with embedded quotes does not desync ──────────────────────────────────
F="$(tree o)"
cat > "$F/crates/svc/src/lib.rs" <<'RS'
pub async fn add_member(pool: &PgPool, caller: ProfileId) -> Result<()> {
    let row = sqlx::query!(r#"SELECT "id" FROM "kb_profiles" WHERE handle = 'a"b'"#);
    let emitter = temper_substrate::writes::resolve_emitter(pool, caller, "web")
        .await?;
    Ok(())
}
RS
run_case "(o) raw SQL with embedded quotes ahead of a baselined site passes" "$F" 0 "$OK"

# ── (p) a shrink, recorded ─────────────────────────────────────────────────────────────────────
F="$(tree p)"
cat > "$F/crates/svc/src/lib.rs" <<'RS'
pub async fn add_member(pool: &PgPool, caller: ProfileId, surface: Surface) -> Result<()> {
    let emitter = temper_substrate::writes::resolve_emitter(pool, caller, surface.marker()).await?;
    Ok(())
}
RS
printf '' | baseline "$F"
run_case "(p) a removed site with the baseline lowered passes" "$F" 0 "$OK" "0 hard-coded surface(s)"

# ── (q) the goal state ─────────────────────────────────────────────────────────────────────────
F="$(tree q)"
cat > "$F/crates/svc/src/lib.rs" <<'RS'
pub fn nothing() {}
RS
printf '' | baseline "$F"
git -C "$F" -c user.email=t@t -c user.name=t commit -qam zero
run_case "(q) no sites and an empty baseline passes" "$F" 0 "$OK"

# ── (r) a site after an inline test module ────────────────────────────────────────────────────
F="$(tree r)"
append "$F" crates/svc/src/lib.rs <<'RS'

#[cfg(test)]
mod tests {
    fn helper() { let s = "}"; let _ = s; }
    #[test]
    fn t() { let _ = resolve_emitter(pool, p, "cli"); }
}

pub async fn after(pool: &PgPool, p: ProfileId) { let _ = resolve_emitter(pool, p, "web").await; }
RS
run_case "(r) a site after an inline test module reds; the module's own site does not" "$F" 1 "$GREW" 'crates/svc/src/lib.rs  "web": 2 site(s), baseline 1'
if SCAN_ROOT="$F" RATCHET_BASE=none bash "$AUDIT" 2>&1 | grep -qF '"cli"'; then
    echo "  FAIL  (r) the test module's \"cli\" site was counted"; FAIL=$((FAIL + 1))
else
    echo "  ok    (r) the test module's \"cli\" site is not counted"; PASS=$((PASS + 1))
fi

# ── (s) a blobless clone that cannot fetch the base's baseline ─────────────────────────────────
F="$(tree s)"
append "$F" crates/svc/src/lib.rs <<'RS'
pub async fn g(pool: &PgPool, caller: ProfileId) { let _ = resolve_emitter(pool, caller, "web").await; }
RS
printf 'crates/svc/src/lib.rs\tweb\t2\n' | baseline "$F"
git -C "$F" -c user.email=t@t -c user.name=t commit -qam head
git -C "$F" config uploadpack.allowFilter true
CLONE="$WORK/s-clone"
git clone -q --filter=blob:none --no-local "file://$F" "$CLONE" 2>/dev/null
mv "$F" "$F.unreachable"
if git -C "$CLONE" cat-file -e "HEAD~1:$BASELINE_REL" 2>/dev/null; then
    echo "  FAIL  (s) fixture: the clone holds the base's baseline blob, so it reproduces nothing"
    FAIL=$((FAIL + 1))
else
    EXTRA_ENV=(RATCHET_BASE=HEAD~1)
    run_case "(s) an unfetchable base baseline exits 2, not 'no baseline'" "$CLONE" 2 "exists but could not be read"
fi

# ── (t) a test-gated out-of-line declaration with a trailing comment ───────────────────────────
F="$(tree t)"
append "$F" crates/svc/src/lib.rs <<'RS'

#[cfg(test)]
mod tests; // the sibling file

pub async fn after(pool: &PgPool, p: ProfileId) { let _ = resolve_emitter(pool, p, "web").await; }
RS
run_case "(t) a site after 'mod tests; // comment' reds" "$F" 1 "$GREW" 'crates/svc/src/lib.rs  "web": 2 site(s), baseline 1'

# ── (u) a ')' char literal inside the arguments ────────────────────────────────────────────────
F="$(tree u)"
append "$F" crates/svc/src/paren.rs <<'RS'
pub async fn f(pool: &PgPool, p: ProfileId, c: char) {
    let e = resolve_emitter(pool, p, if c == ')' { "cli" } else { "web" }).await;
}
RS
run_case "(u) a ')' char literal does not end the argument read" "$F" 1 "$GREW" 'crates/svc/src/paren.rs  "cli": 1' 'crates/svc/src/paren.rs  "web": 1'

# ── (v), (w) char literals holding a double quote ──────────────────────────────────────────────
F="$(tree v)"
append "$F" crates/svc/src/quote.rs <<'RS'
pub async fn f(pool: &PgPool, p: ProfileId) { let q = '"'; let e = resolve_emitter(pool, p, "web").await; }
RS
run_case "(v) a site after a '\"' char literal reds, counted once" "$F" 1 "$GREW" 'crates/svc/src/quote.rs  "web": 1 site(s), baseline 0'

F="$(tree w)"
append "$F" crates/svc/src/quote.rs <<'RS'
pub async fn f(pool: &PgPool, p: ProfileId) { let q = '\"'; let e = resolve_emitter(pool, p, "web").await; }
RS
run_case "(w) a site after a '\\\"' char literal reds, counted once" "$F" 1 "$GREW" 'crates/svc/src/quote.rs  "web": 1 site(s), baseline 0'

# ── (x) the definition is not a call ───────────────────────────────────────────────────────────
# Its parameter text holds a literal, so reading it as a call would count one.
F="$(tree x)"
cat > "$F/crates/substrate/src/writes.rs" <<'RS'
pub async fn resolve_emitter(executor: E, profile: ProfileId, surface: Marker<"web">) -> Result<EntityId> {
    todo!()
}
RS
run_case "(x) fn resolve_emitter( with a literal in its parameters is not counted" "$F" 0 "$OK" "1 hard-coded surface(s)"

# ── (y) a net-new site admitted by a raised row in another file ────────────────────────────────
F="$(tree y)"
append "$F" crates/svc/src/new.rs <<'RS'
pub async fn f(pool: &PgPool, p: ProfileId) { let _ = resolve_emitter(pool, p, "web").await; }
RS
printf 'crates/svc/src/lib.rs\tweb\t1\ncrates/svc/src/new.rs\tweb\t1\n' | baseline "$F"
run_case "(y) a new file's raised row reds by surface total" "$F" 1 "$RAISED" '"web": baseline total 2, base total 1'

# ── (z) a site moved between files ─────────────────────────────────────────────────────────────
F="$(tree z)"
mkdir -p "$F/crates/svc/src/members"
git -C "$F" mv crates/svc/src/lib.rs crates/svc/src/members/add.rs
printf 'pub mod members;\n' > "$F/crates/svc/src/lib.rs"
printf 'crates/svc/src/members/add.rs\tweb\t1\n' | baseline "$F"
run_case "(z) a moved site with the baseline updated per file passes" "$F" 0 "$OK" "baseline totals no higher"

# ── (aa)-(ad) CI base resolution ───────────────────────────────────────────────────────────────
F="$(tree aa)"
EXTRA_ENV=(GITHUB_ACTIONS=true GITHUB_EVENT_NAME=pull_request RATCHET_BASE=)
run_case "(aa) a CI pull_request run with no base exits 2" "$F" 2 "a pull_request run with no base revision"
EXTRA_ENV=(GITHUB_ACTIONS=true GITHUB_EVENT_NAME=merge_group RATCHET_BASE=)
run_case "(ab) a CI merge_group run with no base exits 2" "$F" 2 "a merge_group run with no base revision"
EXTRA_ENV=(GITHUB_ACTIONS=true GITHUB_EVENT_NAME=push RATCHET_BASE=)
run_case "(ac) a CI push with no base passes, noted" "$F" 0 "$OK" "no base revision (a push"
EXTRA_ENV=(GITHUB_ACTIONS=true RATCHET_BASE=0000000000000000000000000000000000000000)
run_case "(ad) an unresolvable base in CI exits 2" "$F" 2 "cannot resolve the base revision"

# ── (ae), (af) a base with no baseline ─────────────────────────────────────────────────────────
F="$(tree ae)"
git -C "$F" rm -q "$BASELINE_REL"
mkdir -p "$F/.github/scripts"
printf '#!/usr/bin/env bash\n' > "$F/.github/scripts/audit-hardcoded-emitter-surfaces.sh"
git -C "$F" add -A && git -C "$F" -c user.email=t@t -c user.name=t commit -qm "gate without baseline"
printf 'crates/svc/src/lib.rs\tweb\t1\n' | baseline "$F"
run_case "(ae) a base carrying the gate but no baseline reds" "$F" 1 "carries this gate but no"

F="$(tree af)"
git -C "$F" rm -q "$BASELINE_REL"
git -C "$F" -c user.email=t@t -c user.name=t commit -qm "no gate yet"
printf 'crates/svc/src/lib.rs\tweb\t1\n' | baseline "$F"
run_case "(af) a base with neither the gate nor a baseline passes, noted" "$F" 0 "$OK" "this change introduces them"

# ── (ag) the api/ entry points ─────────────────────────────────────────────────────────────────
F="$(tree ag)"
append "$F" api/axum.rs <<'RS'
async fn handler(pool: &PgPool, p: ProfileId) { let _ = resolve_emitter(pool, p, "web").await; }
RS
run_case "(ag) a site in api/*.rs reds" "$F" 1 "$GREW" 'api/axum.rs  "web": 1 site(s), baseline 0'

# ── (ah)-(aj) a malformed baseline ─────────────────────────────────────────────────────────────
# The per-file check keeps one row per key and a sum keeps them all: "new.rs web -1" beside
# "new.rs web 1" once matched the scan per file and summed to the base's total.
F="$(tree ah)"
append "$F" crates/svc/src/new.rs <<'RS'
pub async fn n(pool: &PgPool, p: ProfileId) { let _ = resolve_emitter(pool, p, "web").await; }
RS
printf 'crates/svc/src/lib.rs\tweb\t1\ncrates/svc/src/new.rs\tweb\t-1\ncrates/svc/src/new.rs\tweb\t1\n' | baseline "$F"
run_case "(ah) a negative duplicate row admitting a new site reds as malformed" "$F" 1 "has malformed rows" "positive count: crates/svc/src/new.rs	web	-1"

F="$(tree ai)"
printf 'crates/svc/src/lib.rs\tweb\t1\ncrates/svc/src/lib.rs\tweb\t1\n' | baseline "$F"
run_case "(ai) a key listed twice reds as malformed" "$F" 1 "has malformed rows" 'listed twice: crates/svc/src/lib.rs  "web"'

F="$(tree aj)"
printf 'crates/svc/src/lib.rs\tweb\t1\ncrates/svc/src/other.rs\tweb\t0\n' | baseline "$F"
run_case "(aj) a zero count reds as malformed" "$F" 1 "has malformed rows" "positive count: crates/svc/src/other.rs	web	0"

# ── (ak) a unicode-escape char literal ─────────────────────────────────────────────────────────
F="$(tree ak)"
append "$F" crates/svc/src/uni.rs <<'RS'
pub async fn f(pool: &PgPool, p: ProfileId) { let cs = ['\u{41}','"']; let e = resolve_emitter(pool, p, "web").await; }
RS
run_case "(ak) a site after a '\\u{41}' char literal reds, counted once" "$F" 1 "$GREW" 'crates/svc/src/uni.rs  "web": 1 site(s), baseline 0'

# ── CI wiring ──────────────────────────────────────────────────────────────────────────────────
WF="$REPO_ROOT/.github/workflows/quality-gate.yml"
wired() {
    if grep -qE "^[[:space:]]+(-[[:space:]]+)?run: $2[[:space:]]*$" "$WF"; then
        echo "  ok    $1"; PASS=$((PASS + 1))
    else
        echo "  FAIL  $1 — no one-line step running: $2"; FAIL=$((FAIL + 1))
    fi
}
wired "the gate runs in CI" 'bash \.github/scripts/audit-hardcoded-emitter-surfaces\.sh'
wired "its harness runs in CI" 'bash \.github/scripts/test-audit-hardcoded-emitter-surfaces\.sh'
# The base must reach THIS step: other steps in the file set GITHUB_BASE_SHA too, so a file-wide
# grep would pass with the gate's own env block deleted. Without it a PR run exits 2 (case aa).
gate_line="$(grep -nF 'run: bash .github/scripts/audit-hardcoded-emitter-surfaces.sh' "$WF" | head -1 | cut -d: -f1)"
if [ -n "$gate_line" ] && sed -n "$((gate_line - 3)),$((gate_line - 1))p" "$WF" |
    grep -qF 'GITHUB_BASE_SHA: ${{ github.event.pull_request.base.sha || github.event.merge_group.base_sha }}'; then
    echo "  ok    CI hands the gate step the base revision"; PASS=$((PASS + 1))
else
    echo "  FAIL  CI hands the gate step the base revision: no GITHUB_BASE_SHA env on its step"; FAIL=$((FAIL + 1))
fi

echo ""
echo "test-audit-hardcoded-emitter-surfaces: $PASS passed, $FAIL failed"
[[ "$FAIL" -eq 0 ]]
