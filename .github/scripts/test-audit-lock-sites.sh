#!/usr/bin/env bash
# test-audit-lock-sites.sh — prove audit-lock-sites.sh fails where it must.
#
# Each arm is a mutation: break exactly one thing the gate claims to catch, and require it to go red
# for THAT reason, not merely to go red. The not-a-site arms run the other way: prose that only looks
# like a lock must leave a clean tree clean.
#
# Run: bash .github/scripts/test-audit-lock-sites.sh

set -euo pipefail

SCRIPT="$(git rev-parse --show-toplevel)/.github/scripts/audit-lock-sites.sh"
TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT

pass=0
fail=0

# A fixture tree: one function with a row lock and an advisory lock, one top-level LOCK TABLE, and
# one Rust method that locks a row. Its register baselines all four; the base register equals it.
setup() {
  rm -rf "$TMP/tree"
  mkdir -p "$TMP/tree/migrations" "$TMP/tree/crates/svc/src"
  cat > "$TMP/tree/migrations/20260101000010_first.sql" <<'SQL'
CREATE OR REPLACE FUNCTION public.claim_job(p_id uuid)
RETURNS void LANGUAGE plpgsql AS $$
BEGIN
    PERFORM pg_advisory_xact_lock(hashtext('jobs'));
    PERFORM 1 FROM jobs WHERE id = p_id FOR UPDATE;
END;
$$;

LOCK TABLE jobs IN SHARE MODE;
SQL
  cat > "$TMP/tree/crates/svc/src/lib.rs" <<'RS'
pub struct Svc;

impl Svc {
    pub async fn take(&self, pool: &PgPool, id: Uuid) {
        sqlx::query("SELECT id FROM jobs WHERE id = $1 FOR NO KEY UPDATE")
            .bind(id)
            .execute(pool)
            .await
            .unwrap();
    }
}
RS
  cat > "$TMP/register.toml" <<'TOML'
[baseline]
"sql function claim_job/1 :: FOR UPDATE" = 1
"sql function claim_job/1 :: pg_advisory_xact_lock" = 1
"migrations/20260101000010_first.sql :: top level :: LOCK TABLE" = 1
"crates/svc/src/lib.rs :: Svc::take :: FOR NO KEY UPDATE" = 1
TOML
  cp "$TMP/register.toml" "$TMP/base.toml"
}

run() {
  LOCK_SITES_SCAN_ROOT="$TMP/tree" LOCK_REGISTER_FILE="$TMP/register.toml" \
    LOCK_REGISTER_BASE_FILE="$TMP/base.toml" bash "$SCRIPT"
}

check() { # <name> <expected-exit> <must-contain>
  local name="$1" want="$2" needle="$3"
  local out rc
  set +e
  out="$(run 2>&1)"; rc=$?
  set -e
  if [[ "$rc" == "$want" ]] && grep -qF -- "$needle" <<<"$out"; then
    echo "  ok  — $name"; pass=$((pass+1))
  else
    echo "  FAIL — $name (exit $rc, wanted $want)"; echo "$out" | sed 's/^/        /'
    fail=$((fail+1))
  fi
}

register_scratch() { # a full [[site]] entry for the scratch migration's FOR UPDATE
  cat >> "$TMP/register.toml" <<'TOML'

[[site]]
site = "migrations/20260101000020_scratch.sql :: top level :: FOR UPDATE"
count = 1
key = "jobs row by id"
mode = "FOR UPDATE"
serializes = "the scratch statement against every writer of that row"
rank = 10
alternative = "none considered: a fixture"
TOML
}

echo "audit-lock-sites.sh:"

setup
check "a fully baselined tree passes" 0 "4 lock site(s) in 4 scope(s): 0 registered, 4 in the baseline"

# THE BITE: one unregistered FOR UPDATE in a scratch migration.
setup
printf 'SELECT 1 FROM jobs WHERE id = gen_random_uuid() FOR UPDATE;\n' > "$TMP/tree/migrations/20260101000020_scratch.sql"
check "an unregistered FOR UPDATE in a scratch migration fails" 1 \
  "migrations/20260101000020_scratch.sql :: top level :: FOR UPDATE is a lock site the register does not hold"

# ...and registering it with every column passes again.
register_scratch
check "registering that FOR UPDATE with full columns passes" 0 "1 registered, 4 in the baseline"

# A registered entry missing a column is not a registration.
setup
printf 'SELECT 1 FROM jobs WHERE id = gen_random_uuid() FOR UPDATE;\n' > "$TMP/tree/migrations/20260101000020_scratch.sql"
register_scratch
sed -i.bak '/^alternative = /d' "$TMP/register.toml"
check "a registered site without 'alternative' fails" 1 "lacks alternative"

setup
printf 'SELECT 1 FROM jobs WHERE id = gen_random_uuid() FOR UPDATE;\n' > "$TMP/tree/migrations/20260101000020_scratch.sql"
register_scratch
sed -i.bak 's/^rank = 10/rank = "first"/' "$TMP/register.toml"
check "a non-integer rank fails" 1 "rank must be an integer"

# Baselining the new site instead of registering it: refused against the base.
setup
printf 'SELECT 1 FROM jobs WHERE id = gen_random_uuid() FOR UPDATE;\n' > "$TMP/tree/migrations/20260101000020_scratch.sql"
sed -i.bak '/^\[baseline\]/a\
"migrations/20260101000020_scratch.sql :: top level :: FOR UPDATE" = 1
' "$TMP/register.toml"
check "a baseline entry the base does not hold fails" 1 "is new on this change"

# A second lock in a baselined scope, with the baseline count raised to cover it: refused.
setup
sed -i.bak 's/PERFORM 1 FROM jobs WHERE id = p_id FOR UPDATE;/PERFORM 1 FROM jobs WHERE id = p_id FOR UPDATE; PERFORM 1 FROM jobs WHERE parent = p_id FOR UPDATE;/' \
  "$TMP/tree/migrations/20260101000010_first.sql"
check "a second lock in a baselined scope fails" 1 "takes 2 lock(s); the baseline holds 1"
sed -i.bak 's/"sql function claim_job\/1 :: FOR UPDATE" = 1/"sql function claim_job\/1 :: FOR UPDATE" = 2/' "$TMP/register.toml"
check "raising a baseline count past the base's fails" 1 "rose from 1 to 2"

# A baseline entry whose site is gone, and a count that fell without being lowered.
setup
sed -i.bak '/^LOCK TABLE/d' "$TMP/tree/migrations/20260101000010_first.sql"
check "a baseline entry for a removed site fails until deleted" 1 \
  "baseline entry 'migrations/20260101000010_first.sql :: top level :: LOCK TABLE' matches no lock site now"
setup
sed -i.bak 's/"crates\/svc\/src\/lib.rs :: Svc::take :: FOR NO KEY UPDATE" = 1/"crates\/svc\/src\/lib.rs :: Svc::take :: FOR NO KEY UPDATE" = 2/' "$TMP/register.toml"
cp "$TMP/register.toml" "$TMP/base.toml"
check "a baseline count above the live count fails until lowered" 1 "lower its baseline count from 2 to 1"

# A site both registered and baselined.
setup
cat >> "$TMP/register.toml" <<'TOML'

[[site]]
site = "sql function claim_job/1 :: FOR UPDATE"
count = 1
key = "jobs row by id"
mode = "FOR UPDATE"
serializes = "claims of one job"
rank = 20
alternative = "SKIP LOCKED queue: rejected, a fixture"
TOML
check "a site both registered and baselined fails" 1 "is both registered and in the baseline"

# A later migration redefines the function without its row lock: the old body is not live.
setup
cat > "$TMP/tree/migrations/20260101000030_redefine.sql" <<'SQL'
CREATE OR REPLACE FUNCTION claim_job(p_id uuid)
RETURNS void LANGUAGE plpgsql AS $fn$
BEGIN
    PERFORM pg_advisory_xact_lock(hashtext('jobs'));
END;
$fn$;
SQL
check "a redefinition that drops a lock retires its site" 1 \
  "baseline entry 'sql function claim_job/1 :: FOR UPDATE' matches no lock site now"

# DROP FUNCTION retires every lock of the body.
setup
printf 'DROP FUNCTION IF EXISTS claim_job(uuid);\n' > "$TMP/tree/migrations/20260101000030_drop.sql"
check "DROP FUNCTION retires its sites" 1 \
  "baseline entry 'sql function claim_job/1 :: pg_advisory_xact_lock' matches no lock site now"

# A redefinition that keeps its lock keeps its site's name: still clean.
setup
cat > "$TMP/tree/migrations/20260101000030_redefine.sql" <<'SQL'
CREATE OR REPLACE FUNCTION claim_job(p_id uuid)
RETURNS void LANGUAGE plpgsql AS $fn$
BEGIN
    PERFORM pg_advisory_xact_lock(hashtext('jobs'));
    PERFORM 1 FROM jobs WHERE id = p_id AND live FOR UPDATE;
END;
$fn$;
SQL
check "a redefinition that keeps its locks keeps their names" 0 "4 in the baseline"

# A lock word inside an EXECUTE string in a function body is a site.
setup
cat > "$TMP/tree/migrations/20260101000030_dyn.sql" <<'SQL'
CREATE FUNCTION sweep(p_table text) RETURNS void LANGUAGE plpgsql AS $$
BEGIN
    EXECUTE format('SELECT 1 FROM %I FOR KEY SHARE', p_table);
END;
$$;
SQL
check "a lock in an EXECUTE string is seen" 1 "sql function sweep/1 :: FOR KEY SHARE is a lock site"

# A function with a single-quoted body does not swallow the next function's dollar-quoted body.
setup
cat > "$TMP/tree/migrations/20260101000030_quoted.sql" <<'SQL'
CREATE FUNCTION plain() RETURNS int LANGUAGE sql AS 'SELECT 1';
CREATE FUNCTION lock_one(p uuid) RETURNS void LANGUAGE plpgsql AS $$
BEGIN
    PERFORM 1 FROM jobs WHERE id = p FOR SHARE;
END;
$$;
SQL
check "a single-quoted body does not take the next function's locks" 1 \
  "sql function lock_one/1 :: FOR SHARE is a lock site"
set +e; out="$(run 2>&1)"; set -e
if grep -qF "plain/0" <<<"$out"; then
  echo "  FAIL — plain/0 was charged with lock_one's FOR SHARE"; echo "$out" | sed 's/^/        /'; fail=$((fail+1))
else
  echo "  ok  — plain/0 is charged with nothing"; pass=$((pass+1))
fi

# A new Rust site is named by its impl and fn; an advisory lock is its own mode.
setup
cat >> "$TMP/tree/crates/svc/src/lib.rs" <<'RS'

impl<T: Clone> Queue for Worker<T> {
    async fn hold(&self, tx: &mut Tx) {
        sqlx::query(r#"SELECT pg_try_advisory_xact_lock_shared(hashtextextended($1, 0))"#)
            .execute(tx)
            .await
            .unwrap();
    }
}
RS
check "a Rust advisory lock is named Type::fn" 1 \
  "crates/svc/src/lib.rs :: Worker::hold :: pg_try_advisory_xact_lock_shared is a lock site"

# Prose that only looks like a lock is no site: the tree stays clean.
setup
cat >> "$TMP/tree/migrations/20260101000010_first.sql" <<'SQL'
-- the act takes FOR UPDATE on the row
/* and LOCK TABLE jobs IN SHARE MODE */
COMMENT ON FUNCTION claim_job(uuid) IS
$c$Takes the queue's advisory key, then FOR UPDATE on the job's row.$c$;
COMMENT ON TABLE jobs IS 'rows are locked FOR SHARE by readers';
SELECT _declare('additive', 'adds one FOR NO KEY UPDATE to claim_job');
CREATE FUNCTION refuse() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    -- FOR UPDATE would deadlock here
    RAISE EXCEPTION 'job % is held FOR UPDATE by the act', NEW.id;
END;
$$;
SQL
cat >> "$TMP/tree/crates/svc/src/lib.rs" <<'RS'

// a comment naming FOR UPDATE
/// a doc comment naming pg_advisory_xact_lock(
pub fn help() -> &'static str {
    "@me is not accepted for share — use your handle"
}

pub async fn probe(pool: &PgPool) {
    sqlx::query(
        "SELECT count(*) FROM pg_stat_activity
         -- waits on the take FOR UPDATE
         WHERE query ILIKE '%FOR NO KEY UPDATE%'",
    )
    .execute(pool)
    .await
    .unwrap();
}

#[cfg(test)]
mod tests {
    async fn locks_in_a_test(pool: &PgPool) {
        sqlx::query("SELECT 1 FROM jobs FOR UPDATE").execute(pool).await.unwrap();
    }
}
RS
mkdir -p "$TMP/tree/crates/svc/src/svc"
printf 'async fn t(p: &PgPool) { sqlx::query("SELECT 1 FROM jobs FOR SHARE").execute(p).await.unwrap(); }\n' \
  > "$TMP/tree/crates/svc/src/svc/tests.rs"
check "comments, COMMENT ON, declarations, RAISE text, prose, ILIKE data and tests are no sites" 0 \
  "4 lock site(s) in 4 scope(s)"

# FOR NO KEY UPDATE is not also a FOR UPDATE; FOR KEY SHARE is not also a FOR SHARE.
setup
sed -i.bak 's/FOR NO KEY UPDATE/FOR KEY SHARE/' "$TMP/tree/crates/svc/src/lib.rs"
check "FOR KEY SHARE is its own mode, not FOR SHARE" 1 \
  "crates/svc/src/lib.rs :: Svc::take :: FOR KEY SHARE is a lock site"

# A scan that reads nothing has lost its target.
setup
rm -rf "$TMP/tree/migrations"
check "an empty scan fails" 1 "a scan that reads nothing has lost its target"

# The base comparison is skipped only for a base without a register.
setup
printf '"migrations/20260101000020_scratch.sql :: top level :: FOR UPDATE" = 1\n' >> "$TMP/register.toml"
printf 'SELECT 1 FROM jobs WHERE id = gen_random_uuid() FOR UPDATE;\n' > "$TMP/tree/migrations/20260101000020_scratch.sql"
set +e
out="$(LOCK_SITES_SCAN_ROOT="$TMP/tree" LOCK_REGISTER_FILE="$TMP/register.toml" LOCK_REGISTER_BASE_FILE=none bash "$SCRIPT" 2>&1)"; rc=$?
set -e
if [[ "$rc" == 0 ]] && grep -qF "no base register" <<<"$out"; then
  echo "  ok  — a base without a register compares nothing, and says so"; pass=$((pass+1))
else
  echo "  FAIL — a base without a register (exit $rc)"; echo "$out" | sed 's/^/        /'; fail=$((fail+1))
fi

echo "audit-lock-sites: $pass passed, $fail failed"
[[ $fail -eq 0 ]]
