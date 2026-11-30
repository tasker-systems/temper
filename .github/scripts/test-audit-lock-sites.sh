#!/usr/bin/env bash
# test-audit-lock-sites.sh — prove audit-lock-sites.sh fails where it must.
#
# Each arm is a mutation: break exactly one thing the gate claims to catch, and require it to go red
# for THAT reason, not merely to go red. The not-a-site arms run the other way: prose that only looks
# like a lock must leave a clean tree clean. The git arms run the base comparison through a real
# repository, as CI does, rather than through the LOCK_REGISTER_BASE_FILE seam.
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
write_tree() { # <dir>
  mkdir -p "$1/migrations" "$1/crates/svc/src"
  cat > "$1/migrations/20260101000010_first.sql" <<'SQL'
CREATE OR REPLACE FUNCTION public.claim_job(p_id uuid)
RETURNS void LANGUAGE plpgsql AS $$
BEGIN
    PERFORM pg_advisory_xact_lock(hashtext('jobs'));
    PERFORM 1 FROM jobs WHERE id = p_id FOR UPDATE;
END;
$$;

LOCK TABLE jobs IN SHARE MODE;
SQL
  cat > "$1/crates/svc/src/lib.rs" <<'RS'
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
}

write_register() { # <file>
  cat > "$1" <<'TOML'
[baseline]
"sql function claim_job/1 :: FOR UPDATE on jobs" = 1
"sql function claim_job/1 :: pg_advisory_xact_lock on hashtext 'jobs'" = 1
"migrations/20260101000010_first.sql :: top level :: LOCK TABLE jobs IN SHARE MODE" = 1
"crates/svc/src/lib.rs :: Svc::take :: FOR NO KEY UPDATE on jobs" = 1
TOML
}

setup() {
  rm -rf "$TMP/tree"
  write_tree "$TMP/tree"
  write_register "$TMP/register.toml"
  cp "$TMP/register.toml" "$TMP/base.toml"
}

run() {
  LOCK_SITES_SCAN_ROOT="$TMP/tree" LOCK_REGISTER_FILE="$TMP/register.toml" \
    LOCK_REGISTER_BASE_FILE="$TMP/base.toml" bash "$SCRIPT"
}

verdict() { # <name> <expected-exit> <must-contain> <actual-exit> <output>
  if [[ "$4" == "$2" ]] && grep -qF -- "$3" <<<"$5"; then
    echo "  ok  — $1"; pass=$((pass+1))
  else
    echo "  FAIL — $1 (exit $4, wanted $2)"; echo "$5" | sed 's/^/        /'
    fail=$((fail+1))
  fi
}

check() { # <name> <expected-exit> <must-contain>
  local out rc
  set +e
  out="$(run 2>&1)"; rc=$?
  set -e
  verdict "$1" "$2" "$3" "$rc" "$out"
}

scratch() { # a statement in a scratch migration after the fixture's
  printf '%s\n' "$1" > "$TMP/tree/migrations/20260101000020_scratch.sql"
}

register_scratch() { # a full [[site]] entry for the scratch migration's FOR UPDATE
  cat >> "$TMP/register.toml" <<'TOML'

[[site]]
site = "migrations/20260101000020_scratch.sql :: top level :: FOR UPDATE on jobs"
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
scratch 'SELECT 1 FROM jobs WHERE id = gen_random_uuid() FOR UPDATE;'
check "an unregistered FOR UPDATE in a scratch migration fails" 1 \
  "migrations/20260101000020_scratch.sql :: top level :: FOR UPDATE on jobs is a lock site the register does not hold"

# ...and registering it with every column passes again.
register_scratch
check "registering that FOR UPDATE with full columns passes" 0 "1 registered, 4 in the baseline"

# A registered entry missing a column is not a registration.
setup
scratch 'SELECT 1 FROM jobs WHERE id = gen_random_uuid() FOR UPDATE;'
register_scratch
sed -i.bak '/^alternative = /d' "$TMP/register.toml"
check "a registered site without 'alternative' fails" 1 "lacks alternative"

setup
scratch 'SELECT 1 FROM jobs WHERE id = gen_random_uuid() FOR UPDATE;'
register_scratch
sed -i.bak 's/^rank = 10/rank = "first"/' "$TMP/register.toml"
check "a non-integer rank fails" 1 "rank must be an integer"

# A registered site's second lock, its count raised but its columns left as they were.
setup
scratch 'SELECT 1 FROM jobs WHERE id = gen_random_uuid() FOR UPDATE; SELECT 1 FROM jobs WHERE id = gen_random_uuid() FOR UPDATE;'
register_scratch
cp "$TMP/register.toml" "$TMP/base.toml"
sed -i.bak 's/^count = 1/count = 2/' "$TMP/register.toml"
check "a registered count raised with its columns unchanged fails" 1 "rose from 1 to 2 lock(s) with its columns unchanged"
sed -i.bak 's/^serializes = .*/serializes = "both scratch statements, each against every writer of its row"/' "$TMP/register.toml"
check "a registered count raised with its columns rewritten passes" 0 "2 registered, 4 in the baseline"

# Baselining the new site instead of registering it: refused against the base.
setup
scratch 'SELECT 1 FROM jobs WHERE id = gen_random_uuid() FOR UPDATE;'
sed -i.bak '/^\[baseline\]/a\
"migrations/20260101000020_scratch.sql :: top level :: FOR UPDATE on jobs" = 1
' "$TMP/register.toml"
check "a baseline entry the base does not hold fails" 1 "is new on this change"

# A second lock on the same table in a baselined scope, with the baseline count raised to cover it.
setup
sed -i.bak 's/PERFORM 1 FROM jobs WHERE id = p_id FOR UPDATE;/PERFORM 1 FROM jobs WHERE id = p_id FOR UPDATE; PERFORM 1 FROM jobs WHERE parent = p_id FOR UPDATE;/' \
  "$TMP/tree/migrations/20260101000010_first.sql"
check "a second lock in a baselined scope fails" 1 "takes 2 lock(s); the baseline holds 1"
sed -i.bak "s/\"sql function claim_job\/1 :: FOR UPDATE on jobs\" = 1/\"sql function claim_job\/1 :: FOR UPDATE on jobs\" = 2/" "$TMP/register.toml"
check "raising a baseline count past the base's fails" 1 "rose from 1 to 2"

# Swapping a baselined lock onto another table is a new site, not the old one.
setup
sed -i.bak 's/SELECT id FROM jobs WHERE/SELECT id FROM accounts WHERE/' "$TMP/tree/crates/svc/src/lib.rs"
check "a baselined lock moved to another table is a new site" 1 \
  "crates/svc/src/lib.rs :: Svc::take :: FOR NO KEY UPDATE on accounts is a lock site"

# A subquery's FROM does not name the locked relation.
setup
sed -i.bak 's/WHERE id = p_id FOR UPDATE;/WHERE id = (SELECT j FROM pointers WHERE k = p_id) FOR UPDATE;/' \
  "$TMP/tree/migrations/20260101000010_first.sql"
check "a subquery's FROM is not the locked relation" 0 "4 in the baseline"

# A baseline entry whose site is gone, and a count that fell without being lowered.
setup
sed -i.bak '/^LOCK TABLE/d' "$TMP/tree/migrations/20260101000010_first.sql"
check "a baseline entry for a removed site fails until deleted" 1 \
  "baseline entry 'migrations/20260101000010_first.sql :: top level :: LOCK TABLE jobs IN SHARE MODE' matches no lock site now"
setup
sed -i.bak 's/FOR NO KEY UPDATE on jobs" = 1/FOR NO KEY UPDATE on jobs" = 2/' "$TMP/register.toml"
cp "$TMP/register.toml" "$TMP/base.toml"
check "a baseline count above the live count fails until lowered" 1 "lower its baseline count from 2 to 1"

# A site both registered and baselined.
setup
cat >> "$TMP/register.toml" <<'TOML'

[[site]]
site = "sql function claim_job/1 :: FOR UPDATE on jobs"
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
  "baseline entry 'sql function claim_job/1 :: FOR UPDATE on jobs' matches no lock site now"

# DROP FUNCTION retires every lock of the body.
setup
scratch 'DROP FUNCTION IF EXISTS claim_job(uuid);'
check "DROP FUNCTION retires its sites" 1 \
  "baseline entry \"sql function claim_job/1 :: pg_advisory_xact_lock on hashtext 'jobs'\" matches no lock site now"

# A redefinition that keeps its locks keeps their names: still clean.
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

# Every spelling of the LOCK statement is a site.
setup
scratch 'LOCK kb_events;'
check "LOCK <name>; (ACCESS EXCLUSIVE) is seen" 1 \
  "top level :: LOCK TABLE kb_events IN ACCESS EXCLUSIVE MODE is a lock site"
setup
scratch 'LOCK kb_events NOWAIT;'
check "LOCK <name> NOWAIT is seen" 1 "top level :: LOCK TABLE kb_events IN ACCESS EXCLUSIVE MODE is a lock site"
setup
scratch 'LOCK kb_a, kb_b IN SHARE MODE;'
check "LOCK <a>, <b> IN SHARE MODE is seen" 1 "top level :: LOCK TABLE kb_a, kb_b IN SHARE MODE is a lock site"
setup
scratch 'LOCK "kb_events" IN SHARE MODE;'
check "LOCK \"<name>\" IN SHARE MODE is seen" 1 "top level :: LOCK TABLE kb_events IN SHARE MODE is a lock site"
setup
scratch 'LOCK ONLY kb_events IN ROW EXCLUSIVE MODE;'
check "LOCK ONLY <name> is seen" 1 "top level :: LOCK TABLE kb_events IN ROW EXCLUSIVE MODE is a lock site"

# A lock word inside an EXECUTE string in a function body is a site.
setup
cat > "$TMP/tree/migrations/20260101000030_dyn.sql" <<'SQL'
CREATE FUNCTION sweep(p_table text) RETURNS void LANGUAGE plpgsql AS $$
BEGIN
    EXECUTE format('SELECT 1 FROM %I FOR KEY SHARE', p_table);
END;
$$;
SQL
check "a row lock in an EXECUTE string is seen" 1 "sql function sweep/1 :: FOR KEY SHARE on %I is a lock site"
setup
cat > "$TMP/tree/migrations/20260101000030_dyn.sql" <<'SQL'
CREATE FUNCTION sweep(t text) RETURNS void LANGUAGE plpgsql AS $$
BEGIN
    EXECUTE format('LOCK %I IN SHARE MODE', t);
END;
$$;
SQL
check "LOCK %I IN ... MODE in an EXECUTE string is seen" 1 \
  "sql function sweep/1 :: LOCK TABLE %I IN SHARE MODE is a lock site"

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
  "sql function lock_one/1 :: FOR SHARE on jobs is a lock site"
set +e; out="$(run 2>&1)"; set -e
if grep -qF "plain/0" <<<"$out"; then
  echo "  FAIL — plain/0 was charged with lock_one's FOR SHARE"; echo "$out" | sed 's/^/        /'; fail=$((fail+1))
else
  echo "  ok  — plain/0 is charged with nothing"; pass=$((pass+1))
fi

# A new Rust site is named by its impl and fn, and its advisory key; an advisory lock is its own mode.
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
check "a Rust advisory lock is named Type::fn and its key" 1 \
  "crates/svc/src/lib.rs :: Worker::hold :: pg_try_advisory_xact_lock_shared on hashtextextended is a lock site"

# A '{' or '}' char literal is not a brace: the fn after it is still read, and not as a test.
setup
cat >> "$TMP/tree/crates/svc/src/lib.rs" <<'RS'

#[cfg(test)]
mod tests {
    fn brace(c: char) {
        assert_eq!(c, '{');
    }
}

pub async fn after(pool: &PgPool) {
    sqlx::query("SELECT 1 FROM jobs FOR UPDATE").execute(pool).await.unwrap();
}
RS
check "a '{' char literal does not hide the locks after it" 1 \
  "crates/svc/src/lib.rs :: after :: FOR UPDATE on jobs is a lock site"

# A backslash continuation between the lock words is still one lock.
setup
cat >> "$TMP/tree/crates/svc/src/lib.rs" <<'RS'

pub async fn cont(pool: &PgPool) {
    sqlx::query("SELECT 1 FROM jobs FOR \
                 UPDATE")
        .execute(pool)
        .await
        .unwrap();
}
RS
check "a backslash continuation between lock words is seen" 1 \
  "crates/svc/src/lib.rs :: cont :: FOR UPDATE on jobs is a lock site"

# A \n or \t escape between the lock words is whitespace to SQL; an escaped backslash is not.
setup
cat >> "$TMP/tree/crates/svc/src/lib.rs" <<'RS'

pub async fn esc(pool: &PgPool) {
    sqlx::query("SELECT 1 FROM jobs\nFOR UPDATE").execute(pool).await.unwrap();
    sqlx::query("SELECT 1 FROM jobs FOR\tUPDATE").execute(pool).await.unwrap();
    sqlx::query("SELECT 1 FROM jobs FOR\\tUPDATE").execute(pool).await.unwrap();
}
RS
cat >> "$TMP/register.toml" <<'TOML'

[[site]]
site = "crates/svc/src/lib.rs :: esc :: FOR UPDATE on jobs"
count = 2
key = "jobs rows"
mode = "FOR UPDATE"
serializes = "the escape fixture's two statements"
rank = 30
alternative = "none: a fixture"
TOML
# Registered at exactly 2: a missed escape reads 1 ("Lower 'count'"), a \\t misread reads 3.
check "\\n and \\t escapes between lock words are seen" 0 "6 lock site(s) in 5 scope(s): 2 registered"

# Prose that only looks like a lock is no site: the tree stays clean.
setup
cat >> "$TMP/tree/migrations/20260101000010_first.sql" <<'SQL'
-- the act takes FOR UPDATE on the row
/* and LOCK TABLE jobs IN SHARE MODE */
COMMENT ON FUNCTION claim_job(uuid) IS
$c$Takes the queue's advisory key, then FOR UPDATE on the job's row.$c$;
COMMENT ON TABLE jobs IS 'rows are locked FOR SHARE by readers';
SELECT _declare('additive', 'adds one FOR NO KEY UPDATE to claim_job');
CREATE POLICY jobs_owner ON jobs FOR UPDATE USING (owner = current_user);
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

pub fn why() -> &'static str {
    "could not lock waiters in place; retry"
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
check "comments, COMMENT ON, declarations, CREATE POLICY, RAISE text, prose, ILIKE data and tests are no sites" 0 \
  "4 lock site(s) in 4 scope(s)"

# FOR KEY SHARE is its own mode, not FOR SHARE.
setup
sed -i.bak 's/FOR NO KEY UPDATE/FOR KEY SHARE/' "$TMP/tree/crates/svc/src/lib.rs"
check "FOR KEY SHARE is its own mode, not FOR SHARE" 1 \
  "crates/svc/src/lib.rs :: Svc::take :: FOR KEY SHARE on jobs is a lock site"

# A scan that reads nothing has lost its target.
setup
rm -rf "$TMP/tree/migrations"
check "an empty scan fails" 1 "a scan that reads nothing has lost its target"

# ---- The base comparison through git, as CI runs it (GITHUB_ACTIONS set, no base-file seam). ----
REPO="$TMP/repo"
git_setup() {
  rm -rf "$REPO"
  mkdir -p "$REPO"
  git -C "$REPO" init -q
  write_tree "$REPO"
  git -C "$REPO" add -A
  git -C "$REPO" -c user.name=t -c user.email=t@example.invalid commit -q -m "tree, no register"
  NOREG="$(git -C "$REPO" rev-parse HEAD)"
  mkdir -p "$REPO/.github/scripts"
  write_register "$REPO/.github/scripts/lock-register.toml"
  git -C "$REPO" add -A
  git -C "$REPO" -c user.name=t -c user.email=t@example.invalid commit -q -m "register"
  WITHREG="$(git -C "$REPO" rev-parse HEAD)"
}
git_check() { # <name> <expected-exit> <must-contain> <base>
  local out rc
  set +e
  out="$(cd "$REPO" && env -u GITHUB_BASE_SHA -u LOCK_REGISTER_BASE_FILE -u LOCK_SITES_SCAN_ROOT \
    -u LOCK_REGISTER_FILE GITHUB_ACTIONS=1 bash "$SCRIPT" "$4" 2>&1)"; rc=$?
  set -e
  verdict "$1" "$2" "$3" "$rc" "$out"
}

git_setup
git_check "git: an unresolvable base exits 2 in CI" 2 "cannot resolve the base revision" \
  0000000000000000000000000000000000000000

git_setup
git_check "git: a base without the register says this change seeds it" 0 "this change seeds it" "$NOREG"

git_setup
git_check "git: a base holding the register compares against it" 0 "baseline compared against $WITHREG" "$WITHREG"
sed -i.bak 's/PERFORM 1 FROM jobs WHERE id = p_id FOR UPDATE;/PERFORM 1 FROM jobs WHERE id = p_id FOR UPDATE; PERFORM 1 FROM jobs WHERE parent = p_id FOR UPDATE;/' \
  "$REPO/migrations/20260101000010_first.sql"
sed -i.bak "s/\"sql function claim_job\/1 :: FOR UPDATE on jobs\" = 1/\"sql function claim_job\/1 :: FOR UPDATE on jobs\" = 2/" \
  "$REPO/.github/scripts/lock-register.toml"
git_check "git: a baseline raised against the base's register fails" 1 "rose from 1 to 2" "$WITHREG"

# A register the base's tree holds but whose blob cannot be read (a blobless clone's failed fetch).
git_setup
blob="$(git -C "$REPO" rev-parse "$WITHREG:.github/scripts/lock-register.toml")"
rm -f "$REPO/.git/objects/$(printf %s "$blob" | cut -c1-2)/$(printf %s "$blob" | cut -c3-)"
git_check "git: a register in the base's tree that cannot be read exits 2, never 'seeds it'" 2 \
  "exists at '$WITHREG' but its content could not be read" "$WITHREG"

echo "audit-lock-sites: $pass passed, $fail failed"
[[ $fail -eq 0 ]]
