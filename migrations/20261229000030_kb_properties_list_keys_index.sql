-- The resource list's own index on kb_properties: one small covering index over the six keys it reads.
--
-- The list looks up two things for each resource it shows: its doc_type, and the workflow keys the
-- view kb_resource_workflow_props pivots. Together those keys are a small part of kb_properties, but
-- uq_kb_properties_active, the only other index that can answer them without the table, holds every
-- live row of every key, so the entries a list needs are spread over all of it. This index holds
-- those rows alone.
--
-- What a later edit must not break:
--   * The key list is doc_type plus exactly the keys kb_resource_workflow_props reads
--     (20260728000010). Postgres uses a partial index only when the query's keys are all among the
--     index's, so a key added to the view and not here takes the view off this index: answers stay
--     right, lists get slow. An index predicate cannot be altered, so such a change ships a new
--     index. crates/temper-services/tests/list_property_index_test.rs compares the two.
--   * owner_id leads, because the list probes one resource at a time.
--   * property_value is INCLUDEd so a probe on an all-visible page need not read the table. It adds
--     no new limit on a value's size: uq_kb_properties_active already carries the same value in a
--     wider entry.
--
-- Built in the migration's transaction, not CONCURRENTLY: sqlx sends a migration as one
-- multi-statement string, which CONCURRENTLY refuses, and an interrupted concurrent build leaves an
-- invalid index behind. This build leaves nothing behind when it fails. It holds SHARE on
-- kb_properties for one scan of the table, so property writes wait and reads do not. lock_timeout
-- bounds the wait for that lock, during which later writers queue too. It is 5 s and not the usual
-- 500 ms because a running autovacuum gives way only after deadlock_timeout (1 s by default). An
-- autovacuum against transaction-id wraparound does not give way: the migration then fails whole,
-- and applies on a later run.
SET LOCAL lock_timeout = '5s';

CREATE INDEX idx_kb_properties_list_keys
    ON kb_properties (owner_id, property_key) INCLUDE (property_value)
    WHERE NOT is_folded
      AND owner_table = 'kb_resources'
      AND property_key IN ('doc_type', 'temper-stage', 'temper-mode', 'temper-effort', 'temper-seq',
                           'temper-status');

COMMENT ON INDEX idx_kb_properties_list_keys IS
$c$The live doc_type and workflow-key rows of resources, by resource, with their values. Serves the
resource list's per-resource lookups: doc_type, and the keys kb_resource_workflow_props reads. Its
key list must cover that view's.$c$;

SELECT declare_migration(
    20261229000030,
    'additive',
    'Adds the partial index idx_kb_properties_list_keys on kb_properties (owner_id, property_key) '
    'INCLUDE (property_value), over the live rows of resources for doc_type and the five keys '
    'kb_resource_workflow_props reads, with a COMMENT. Built in the transaction (SHARE on '
    'kb_properties for one scan) under SET LOCAL lock_timeout = 5s: if its lock is not granted in '
    'time, the migration rolls back and the serving deployment is untouched. No table, column, '
    'constraint, function or grant changes, and no answer changes.'
);
