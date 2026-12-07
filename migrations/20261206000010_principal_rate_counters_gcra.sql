-- GCRA state for the rate-limit seam's per-principal doors (temper-services rate_limit::PrincipalDoor):
-- one theoretical arrival time per (principal, door), replacing the fixed window's count.
--
-- tat is when the door would be idle again at the principal's sustained rate. One statement
-- decides and advances it (rate_limit::bump_principal): an INSERT ... ON CONFLICT DO UPDATE ...
-- WHERE, judged on the row's latest version under its lock. LOAD-BEARING: keep it one statement;
-- PgBouncer transaction mode holds no session state, and the guarded upsert is what keeps two
-- concurrent calls from both taking a door's last slot.
--
-- Additive, so the previous release's code runs against the table beside this one, during the
-- deploy or after a rollback:
--   * tat's default '-infinity' reads as an idle door: GREATEST(tat, now()) is now(). Every existing
--     row becomes idle, and a row the previous release inserts without tat is valid.
--   * window_started_at and call_count keep NOT NULL and gain defaults (now() and 0), because this
--     release never writes them. A row it inserts is a fresh window to the previous release, whose
--     statement counts on from it and reads call_count as non-null. Nothing in this release reads
--     them. A later migration drops them and tat's default, once no deployed code writes them.
--
-- Default off: the table is unread and unwritten unless the operator sets a per-principal budget.
--
-- lock_timeout: ALTER TABLE takes ACCESS EXCLUSIVE on the table, and a budgeted call upserts into
-- it, so a bounded wait fails the deploy instead of queueing every budgeted call behind it.

SET LOCAL lock_timeout = '500ms';

ALTER TABLE kb_principal_rate_counters
    ADD COLUMN tat timestamptz NOT NULL DEFAULT '-infinity',
    ALTER COLUMN window_started_at SET DEFAULT now(),
    ALTER COLUMN call_count SET DEFAULT 0;

COMMENT ON TABLE kb_principal_rate_counters IS
  'GCRA state for the rate-limit seam''s per-principal doors. One row per (profile, door); door is '
  'the PrincipalDoor name. tat is decided and advanced by the single guarded upsert in '
  'temper-services rate_limit::bump_principal, safe under PgBouncer transaction mode. Unwritten '
  'unless the operator sets a per-principal budget (default off).';

COMMENT ON COLUMN kb_principal_rate_counters.tat IS
  'Theoretical arrival time: when the door is idle again at the principal''s sustained rate. '
  '-infinity, the default, is idle.';

COMMENT ON COLUMN kb_principal_rate_counters.window_started_at IS
  'Retired: the fixed window this table counted before GCRA. Not written by the GCRA code; its '
  'default (now()) keeps a row that code inserts valid for the previous release. Dropped by a later '
  'migration.';

COMMENT ON COLUMN kb_principal_rate_counters.call_count IS
  'Retired: the fixed window this table counted before GCRA. Not written by the GCRA code; its '
  'default (0) keeps a row that code inserts valid for the previous release. Dropped by a later '
  'migration.';

SELECT declare_migration(
    20261206000010,
    'additive',
    'GCRA for the per-principal rate-limit doors. kb_principal_rate_counters gains tat timestamptz '
    'NOT NULL DEFAULT ''-infinity'' (an idle door, so existing rows and rows the previous release '
    'inserts stay valid). window_started_at and call_count keep NOT NULL and gain DEFAULT now() and '
    'DEFAULT 0: this release does not write them, and a row it inserts is a fresh window to the '
    'previous release''s statement. No column is removed or loses a constraint, so the previous '
    'release reads and writes rows this release inserted, during the deploy or after a rollback.'
);
