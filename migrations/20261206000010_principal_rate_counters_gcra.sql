-- GCRA state for the rate-limit seam's per-principal doors (temper-services rate_limit::PrincipalDoor):
-- one theoretical arrival time per (principal, door), replacing the fixed window's count.
--
-- tat is when the door would be idle again at the principal's sustained rate. One statement
-- decides and advances it (rate_limit::bump_principal): an INSERT ... ON CONFLICT DO UPDATE ...
-- WHERE, judged on the row's latest version under its lock. LOAD-BEARING: keep it one statement;
-- PgBouncer transaction mode holds no session state, and the guarded upsert is what keeps two
-- concurrent calls from both taking a door's last slot.
--
-- Additive so a deploy can overlap old and new code:
--   * tat's default '-infinity' reads as an idle door: GREATEST(tat, now()) is now(). Every existing
--     row becomes idle, and a row an old function inserts without tat is valid. The default stays
--     until the retired columns are dropped.
--   * window_started_at and call_count lose NOT NULL, because the new code never writes them. Old
--     functions still running during the deploy keep writing them. Nothing reads them. A later
--     migration drops them, once no deployed code writes them.
--
-- Default off: the table is unread and unwritten unless the operator sets a per-principal budget.
--
-- lock_timeout: ALTER TABLE takes ACCESS EXCLUSIVE on the table, and a budgeted call upserts into
-- it, so a bounded wait fails the deploy instead of queueing every budgeted call behind it.

SET LOCAL lock_timeout = '500ms';

ALTER TABLE kb_principal_rate_counters
    ADD COLUMN tat timestamptz NOT NULL DEFAULT '-infinity',
    ALTER COLUMN window_started_at DROP NOT NULL,
    ALTER COLUMN call_count DROP NOT NULL;

COMMENT ON TABLE kb_principal_rate_counters IS
  'GCRA state for the rate-limit seam''s per-principal doors. One row per (profile, door); door is '
  'the PrincipalDoor name. tat is decided and advanced by the single guarded upsert in '
  'temper-services rate_limit::bump_principal, safe under PgBouncer transaction mode. Unwritten '
  'unless the operator sets a per-principal budget (default off).';

COMMENT ON COLUMN kb_principal_rate_counters.tat IS
  'Theoretical arrival time: when the door is idle again at the principal''s sustained rate. '
  '-infinity, the default, is idle.';

COMMENT ON COLUMN kb_principal_rate_counters.window_started_at IS
  'Retired: the fixed window this table counted before GCRA. Never read; dropped by a later migration.';

COMMENT ON COLUMN kb_principal_rate_counters.call_count IS
  'Retired: the fixed window this table counted before GCRA. Never read; dropped by a later migration.';

SELECT declare_migration(
    20261206000010,
    'additive',
    'GCRA for the per-principal rate-limit doors. kb_principal_rate_counters gains tat timestamptz '
    'NOT NULL DEFAULT ''-infinity'' (an idle door, so existing rows and rows written by old code stay '
    'valid). window_started_at and call_count drop NOT NULL: the new code does not write them, and '
    'old code still does during the deploy. No column is removed, so code on either side of the deploy '
    'reads and writes the table.'
);
