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
baseline() { { echo '# baseline'; cat; } > "$1/$BASELINE_REL"; }

# run_case NAME ROOT EXPECTED_EXIT [EXPECTED_SUBSTRING…]
# Every red case pins its reason with a substring: it asserts the gate failed FOR THE REASON THE
# FIXTURE CONSTRUCTED, not merely that it failed.
run_case() {
    local name="$1" root="$2" expected_exit="$3"; shift 3
    local output actual_exit=0
    output="$(cd "$root" && SCAN_ROOT="$root" RATCHET_BASE=HEAD GITHUB_ACTIONS='' bash "$AUDIT" 2>&1)" || actual_exit=$?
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
real_out="$(RATCHET_BASE=none bash "$AUDIT" 2>&1)" || real_exit=$?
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
run_case "(h) a baseline raised above the base's copy reds" "$F" 1 "$RAISED" '"web": baseline 2, base 1'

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

echo ""
echo "test-audit-hardcoded-emitter-surfaces: $PASS passed, $FAIL failed"
[[ "$FAIL" -eq 0 ]]
