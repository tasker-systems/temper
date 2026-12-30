-- The clock of a context or cognitive map (`anchor_staleness`, behind context_analytics and
-- cogmap_analytics) works out what the reader may read once per call. Every edge homed on the anchor
-- used to ask again, twice, so the cost was the reader's visible set times the anchor's edges.
--
-- The rule is unchanged, and so is every answer. An edge counts when both of its ends are readable or
-- are resources homed on this anchor. A region counts when the reader can see a live member of it.
--
-- What a later edit must not break:
--   * No readability function is called from a clause that sees an edge or region row. The readable
--     things are one set, and rows are joined to it.
--   * The set tests stay top-level `IN (SELECT …)`. Under an OR they become filters that Postgres
--     hashes only while it expects the set to fit in memory.
--   * Neither arm filters on `is_folded`: a fold advances `last_event_id` and is a touch.
--   * A resource homed on this anchor counts even when it is deleted. A deletion changes the
--     formation, so it must not make the anchor read fresh. The reader may read the anchor (the gate),
--     so naming its own resources discloses nothing; an end homed elsewhere still has to be readable.
--
-- `the_anchor_clock_asks_what_is_visible_once` counts the calls.
--
-- Additive: CREATE OR REPLACE at a byte-identical signature and return columns, returning the same row.

CREATE OR REPLACE FUNCTION anchor_staleness(
    p_anchor_table text, p_anchor_id uuid, p_principal_kind text, p_principal_id uuid)
RETURNS TABLE(materialized_at timestamptz, latest_touch timestamptz, is_stale boolean)
LANGUAGE sql STABLE AS $$
    WITH gate AS (
        -- The gate of anchor_shape, word for word: one rule in two places reads the same in both.
        -- Always one row.
        SELECT (
            (p_principal_kind = 'profile'
                 AND anchor_readable_by_profile(p_principal_id, p_anchor_table, p_anchor_id))
            OR (p_principal_kind = 'cogmap'
                 AND p_anchor_table = 'kb_cogmaps'
                 AND p_principal_id = p_anchor_id
                 AND EXISTS (SELECT 1 FROM kb_cogmaps m WHERE m.id = p_anchor_id))
        ) AS readable
    ),
    mat AS (
        -- The same column off the same two tables as anchor_shape's `clock`. Not gated here: the
        -- final WHERE yields no row to a caller who fails the gate.
        SELECT ev.occurred_at AS materialized_at
        FROM (
            SELECT c.shape_materialized_event_id AS eid FROM kb_contexts c
             WHERE p_anchor_table = 'kb_contexts' AND c.id = p_anchor_id
            UNION ALL
            SELECT m.shape_materialized_event_id FROM kb_cogmaps m
             WHERE p_anchor_table = 'kb_cogmaps' AND m.id = p_anchor_id
        ) a
        LEFT JOIN kb_events ev ON ev.id = a.eid
    ),
    readable AS MATERIALIZED (
        SELECT r.end_table, r.end_id FROM edge_ends_readable_by(p_principal_id) r
         WHERE p_principal_kind = 'profile'
    ),
    -- What an edge may start or end at and still move this clock.
    counted_ends AS MATERIALIZED (
        SELECT r.end_table, r.end_id FROM readable r
        UNION
        SELECT 'kb_resources', h.resource_id
          FROM kb_resource_homes h
         WHERE p_principal_kind = 'profile'
           AND h.anchor_table = p_anchor_table
           AND h.anchor_id    = p_anchor_id
    ),
    counted_regions AS MATERIALIZED (
        -- A region the reader can see nothing in is not a region the reader can see.
        SELECT DISTINCT reg.id
          FROM kb_cogmap_regions reg
          JOIN kb_cogmap_region_members m ON m.region_id = reg.id AND m.member_table = 'kb_resources'
          JOIN readable v ON v.end_table = 'kb_resources' AND v.end_id = m.member_id
          JOIN kb_resources r ON r.id = m.member_id AND r.is_active
         WHERE reg.home_anchor_table = p_anchor_table
           AND reg.home_anchor_id    = p_anchor_id
    ),
    touch AS (
        SELECT max(occurred_at) AS latest_touch FROM (
            SELECT ev.occurred_at
              FROM counted_regions c
              JOIN kb_cogmap_regions reg ON reg.id = c.id
              JOIN kb_events ev ON ev.id = reg.last_event_id
             WHERE p_principal_kind <> 'cogmap'
            UNION ALL
            SELECT ev.occurred_at
              FROM kb_edges e
              JOIN kb_events ev ON ev.id = e.last_event_id
             WHERE p_principal_kind <> 'cogmap'
               AND e.home_anchor_table = p_anchor_table
               AND e.home_anchor_id    = p_anchor_id
               AND (e.source_table::text, e.source_id) IN (SELECT c.end_table, c.end_id FROM counted_ends c)
               AND (e.target_table::text, e.target_id) IN (SELECT c.end_table, c.end_id FROM counted_ends c)
            UNION ALL
            -- A cognitive map reading itself has no profile to hold a readable set: its own regions
            -- and edges all count. The gate admits it to its own anchor only.
            SELECT ev.occurred_at
              FROM kb_cogmap_regions reg
              JOIN kb_events ev ON ev.id = reg.last_event_id
             WHERE p_principal_kind = 'cogmap'
               AND reg.home_anchor_table = p_anchor_table
               AND reg.home_anchor_id    = p_anchor_id
            UNION ALL
            SELECT ev.occurred_at
              FROM kb_edges e
              JOIN kb_events ev ON ev.id = e.last_event_id
             WHERE p_principal_kind = 'cogmap'
               AND e.home_anchor_table = p_anchor_table
               AND e.home_anchor_id    = p_anchor_id
            UNION ALL
            -- A member that left by an authored act: a deletion and a move out each write one
            -- resource_departed on the home they leave, so both move the clock to the same moment and
            -- it does not say which it was. Read newest first, no further back than the watermark.
            SELECT d.occurred_at
              FROM (SELECT d0.occurred_at
                      FROM kb_events d0
                     WHERE d0.producing_anchor_table = p_anchor_table
                       AND d0.producing_anchor_id    = p_anchor_id
                       AND d0.event_type_id = (SELECT dt.id FROM kb_event_types dt
                                                WHERE dt.name = 'resource_departed')
                       AND d0.occurred_at > coalesce((SELECT materialized_at FROM mat),
                                                     '-infinity'::timestamptz)
                     ORDER BY d0.occurred_at DESC
                     LIMIT 1) d
        ) t
    )
    SELECT mat.materialized_at, touch.latest_touch,
           COALESCE(touch.latest_touch > mat.materialized_at, mat.materialized_at IS NULL)
    FROM mat, touch
    -- Denied and absent are both zero rows. A NULL gate rejects the row.
    WHERE (SELECT readable FROM gate);
$$;

COMMENT ON FUNCTION anchor_staleness(text, uuid, text, uuid) IS
'Whether a context or cognitive map has changed since its shape was last materialized, for one reader.
Compares the anchor''s shape_materialized_event_id with the newest event touching what is homed on it:
regions with a live member the reader can see, edges whose two ends are each readable or a resource
homed here (alive or deleted), and members that left. Folded regions and edges count, because a fold is
a change. One row for an anchor that exists and is readable; no row when it is absent or not readable,
which look the same. The reader''s readable set is worked out once per call.';

SELECT declare_migration(
    20261230000020,
    'additive',
    'Replaces the body of anchor_staleness so the reader''s visible set is worked out once per call '
    'instead of twice per edge. Same signature, columns and row, so a binary written for the earlier body '
    'reads the same answers.'
);
