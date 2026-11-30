#!/usr/bin/env bash
# audit-lock-sites.sh — every lock site is registered, or sits in a baseline that only shrinks.
#
# WHY THIS EXISTS
# ---------------
# Ruling R5 (codebase recon): every lock carries its key, its mode, what it serializes, its global
# rank, and the lock-free alternative it beat. No register held that, and lock sites kept landing
# without one: at least ten PRs after #1323 added sites (governance-row re-checks, team and
# grant-row locks, the SAML subtree FOR SHARE, estate-edge locks, a LOCK TABLE on kb_events, a new
# advisory key in relationship_assert). Ruling 7 of the recon-goal amendments
# (2026-11-30) chose a shrink-only baseline first, not a full inventory up front. This is that
# ratchet: today's sites are a named baseline, and every new site is registered with full columns.
#
# The register is .github/scripts/lock-register.toml; its header states the entry format.
#
# WHAT COUNTS AS A LOCK SITE
# --------------------------
# One of these, matched case-insensitively:
#   - an advisory lock: pg_advisory_lock, pg_advisory_xact_lock, their _shared forms, and the
#     pg_try_ forms of each, written as a call;
#   - a row lock: FOR UPDATE, FOR NO KEY UPDATE, FOR SHARE, FOR KEY SHARE (OF, NOWAIT and
#     SKIP LOCKED are part of the same site);
#   - the LOCK statement in every spelling: LOCK [TABLE] [ONLY] <name> [, ...] [IN <mode> MODE]
#     [NOWAIT], a quoted name, and a format() placeholder (LOCK %I ...); with no IN clause it is
#     ACCESS EXCLUSIVE;
# found in either of two places:
#   - migrations/*.sql. A lock in a function or procedure belongs to the function's LIVE
#     definition: the last CREATE of that name and arity, unless a later DROP removed it. A body a
#     later migration replaced no longer runs, so its locks are not sites. Such a site is named by
#     the function, so it keeps its name when a migration redefines the function around it. A lock
#     outside any function (a DO block, a top-level statement) ran once, when its migration applied,
#     and is named by the migration.
#   - string literals in crates/*/src/**/*.rs, the SQL embedded in shipped Rust, named by file and
#     enclosing Type::fn (or the const/static that holds the SQL). A backslash-newline continuation
#     inside a non-raw string is joined first, and its \n, \r and \t escapes read as spaces, so
#     "FOR \<newline> UPDATE", "jobs\nFOR UPDATE" and "FOR\tUPDATE" are each one lock.
#
# A SITE'S NAME is "<where> :: <scope> :: <lock> on <what>": what a row lock locks is the first
# relation the FROM of its SELECT (or PERFORM) names, at the lock's own parenthesis depth; an
# advisory lock's is its key, summarized as the functions the key calls and the string literals it
# names; a LOCK's is its tables and mode. Moving a lock to another table or key renames its site.
#
# Not a site: text in SQL comments (-- and /* */) or Rust comments; the text of a COMMENT ON, a
# RAISE message, or any other string literal at a migration's top level (outside a function nothing
# EXECUTEs a string); CREATE POLICY's FOR UPDATE (a command, not a lock); a single-quoted literal
# inside SQL embedded in Rust (data, such as an ILIKE pattern); and a lower-case lock word in a Rust
# string that holds no SQL verb (SELECT, PERFORM, UPDATE, DELETE, INSERT, WITH), which is prose
# such as "could not lock waiters in place".
#
# THE RULES (exit 1 on any)
# -------------------------
#   - A site neither registered nor in the baseline fails. So does a site whose count rose past its
#     entry's: a scope's new lock is a new site.
#   - A [[site]] entry missing any column (key, mode, serializes, rank, alternative), or whose rank
#     is not an integer, fails. So does a site both registered and baselined.
#   - A [[site]] count raised against the base's entry, with every column unchanged, fails: the
#     columns must say what the added lock serializes and where it ranks.
#   - An entry, registered or baselined, that matches no site now fails until it is deleted or
#     lowered, so the register never claims a lock that is gone.
#   - The baseline only shrinks. Against the base revision's register, a baseline entry the base
#     does not hold, or a count above the base's, fails: a new site is registered, never baselined.
#
# THE BASE, in order: the first argument; else $GITHUB_BASE_SHA (CI sets it on a pull_request and a
# merge_group); else origin/main. In CI an unresolvable base exits 2, never reads as clean; outside
# CI it warns and skips only the shrink comparison. A CI push to main has no base and skips it with
# a note. Whether the base holds a register is read from its tree (git ls-tree), which a blobless
# clone has locally: only a base whose tree lacks the file has nothing to compare (the change that
# seeds it). A register the tree holds but whose content cannot be read exits 2 in CI.
#
# NOT CHECKED
# -----------
#   - Implicit locks: the row locks every UPDATE, DELETE and INSERT ... ON CONFLICT takes, the
#     KEY SHARE a foreign-key check takes, the table locks DDL takes. Only a lock the SQL names is a
#     site.
#   - A lock taken through SQL assembled at run time from pieces: format!/concat! in Rust or
#     format()/|| in plpgsql that splits the lock words, or picks the mode from a variable. A lock
#     written whole inside an EXECUTE string in a function body IS seen, LOCK %I ... included;
#     its relation is then the placeholder (%I), so which table it locks is not in its name.
#   - A swap the name does not carry. A row lock's name holds the first relation its FROM reads,
#     not a join's other tables or a FOR UPDATE OF narrowing; an advisory key's name holds its
#     functions and literals, not its variables, so hashtextextended($1) and hashtextextended($2)
#     are one key. A lock moved within those is the same site. A key with no call and no literal
#     (pg_advisory_xact_lock(v_key), ...($1)) is named by its raw argument text instead, so
#     renaming that variable renames the site.
#   - Prose that reads as a LOCK statement where the scanner reads SQL: a string literal inside a
#     function body other than a RAISE message (USING HINT = 'lock rows in key order'), or a Rust
#     string holding both an SQL verb and words such as "lock wait" before IN, NOWAIT or ','. It
#     fails loud, as an unregistered site, rather than hiding one; none is on main.
#   - A lower-case lock word in a Rust string fragment with no SQL verb (" for update" alone).
#   - A caller of a locking function: the lock is the function's site, not each caller's. Which
#     path takes which locks, and in what order, is the rank column's job, not this scanner's.
#   - SQL anywhere else: crates/*/tests, benches and examples; sibling test-module files under
#     src/ (tests.rs, *_tests.rs, *_test.rs, src/**/tests/) and inline 'mod tests' / 'mod test'
#     blocks; migrations/templates, tools/, scripts/, packages/ and the .sqlx caches.
#   - A SQL-standard function body (BEGIN ATOMIC ... END, no dollar quotes): its locks read as the
#     migration's top-level statements, named by the migration rather than the function. None exist.
#   - Overloads apart by name and arity only: two overloads of one name with the same number of
#     parameters share a name here, so one's redefinition retires the other's body.
#   - Rust scopes are found by a lexer, not a parser: a site is named by the innermost fn, mod and
#     impl around it, and two same-named fns in one file (two impls' 'new') share one name.
#
# USAGE
#   .github/scripts/audit-lock-sites.sh [BASE_REF]   # verify (CI, cargo make tripwires)
#   .github/scripts/audit-lock-sites.sh --list       # print the current site set, in the
#                                                    # register's [baseline] format, for review
#   (UPDATE_BASELINE=1 is the same as --list)
#
# Exit 0 = every site is held and the baseline did not grow; 1 = otherwise; 2 = CI could not
# resolve the base.
#
# TEST SEAMS (used by test-audit-lock-sites.sh, never in CI):
#   LOCK_SITES_SCAN_ROOT     — scan this directory's crates/ and migrations/ instead of the repo's
#   LOCK_REGISTER_FILE       — read the register from this file
#   LOCK_REGISTER_BASE_FILE  — the base revision's register, or "none" for a base without one
#
# Needs python3 >= 3.11 (tomllib). The scanner is audit-lock-sites.py: bash cannot lex dollar-quoted
# plpgsql bodies or Rust raw strings, and those are where the locks live.

set -euo pipefail

exec python3 -I "$(dirname "$0")/audit-lock-sites.py" "$@"
