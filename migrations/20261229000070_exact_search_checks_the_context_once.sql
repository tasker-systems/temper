-- The exact arm asks once per search whether the reader may read the context or cognitive map it is
-- limited to. It used to ask again for every resource that matched the words, and the answer cannot
-- differ between them: it depends only on the reader and the anchor.
--
-- The body is 20261229000060's with that one call moved into a subquery that names no column.
--
-- What a later edit must not break: the call stays in a form Postgres runs once.
-- `the_exact_arm_checks_its_anchor_once` counts the calls.
--
-- Additive: CREATE OR REPLACE at a byte-identical signature and return columns, returning the same rows.

CREATE OR REPLACE FUNCTION __temper_ungated_find_exact(
    p_visible_ids   uuid[],
    p_query         text,
    p_bound_ids     uuid[]  DEFAULT NULL,
    p_anchor_table  varchar DEFAULT NULL,
    p_anchor_id     uuid    DEFAULT NULL,
    p_anchor_reader uuid    DEFAULT NULL,
    p_doc_type      text    DEFAULT NULL,
    p_limit         int     DEFAULT NULL,
    p_offset        int     DEFAULT 0)
RETURNS TABLE (resource_id uuid, fts_norm real)
LANGUAGE sql STABLE AS $$
    SELECT s.rid, s.score
      FROM (
        SELECT r.id AS rid,
               (ts_rank(si.search_vector, websearch_to_tsquery('english', p_query), 33))::real
                   AS score
          FROM kb_resource_search_index si
          JOIN kb_resources_live r                     ON r.id = si.resource_id
          -- The verdict, handed in. NOT `= ANY` — see 20260808000030's header.
          JOIN unnest(p_visible_ids) AS v(resource_id) ON v.resource_id = r.id
         WHERE p_query IS NOT NULL AND p_query <> ''
           AND si.search_vector @@ websearch_to_tsquery('english', p_query)
           -- The bound. NULL is unbounded; '{}' admits nothing.
           AND (p_bound_ids IS NULL OR r.id = ANY(p_bound_ids))
           AND (p_doc_type IS NULL OR EXISTS (
                 SELECT 1 FROM kb_resource_doc_type dt
                  WHERE dt.resource_id = r.id AND dt.doc_type = p_doc_type))
           -- The anchor guard, BOTH kinds (ADJ-1). `anchor_readable_by_profile` dispatches on the
           -- table and fails closed on an unknown or NULL one; `COALESCE(…, false)` so a NULL
           -- reader denies. An unreadable anchor renders as an empty stage, never an error.
           -- The inner SELECT names no column, so it runs once per search. Bare, it runs once per
           -- matching resource.
           AND (p_anchor_id IS NULL OR (
                 (SELECT COALESCE(anchor_readable_by_profile(
                                    p_anchor_reader, p_anchor_table, p_anchor_id), false))
                 AND EXISTS (
                   SELECT 1 FROM kb_resource_homes h
                    WHERE h.resource_id = r.id
                      AND h.anchor_table = p_anchor_table
                      AND h.anchor_id = p_anchor_id)))
      ) s
     ORDER BY s.score DESC, s.rid
     LIMIT p_limit OFFSET p_offset;
$$;

SELECT declare_migration(
    20261229000070,
    'additive',
    'Moves the anchor readability call of __temper_ungated_find_exact into a subquery that runs once per '
    'search. Same signature, rows, scores and order, so a binary written for the earlier body reads the '
    'same answers.'
);
