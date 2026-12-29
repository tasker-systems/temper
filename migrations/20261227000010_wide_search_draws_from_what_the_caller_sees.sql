-- An unscoped wide search ranks from what the caller can see. The body it replaces (20260810000010)
-- drew the p_k nearest chunks of the whole table and applied visibility, liveness and doc type to
-- that draw, so a caller whose readable resources were not among the instance's nearest p_k chunks
-- got an empty answer while matching resources were visible to them, and more often as the instance
-- grew.
--
-- The eligible set (visible, live, bound, anchor, doc type) is now decided first, on every path. An
-- unscoped call then scores all of it when it holds at most wide_exhaustive_ceiling() chunks. Above
-- that it draws the p_k nearest chunks OF THE ELIGIBLE SET from the HNSW index, wider if their owners
-- cannot fill the page asked for, and scores the whole set after all if the index stops before
-- finding what was asked of it. Scoped calls stay exhaustive at any size.
--
-- What a later edit must not break:
--   1. EVERY NARROWING HAPPENS BEFORE THE DRAW. A predicate applied to the draw's output brings the
--      empty answer back for whoever that predicate excludes most.
--   2. A SHORT DRAW IS NOT AN ANSWER. The index scan stops at hnsw.max_scan_tuples, so fewer chunks
--      than asked for means it gave up, not that there were no more: score the whole set. A full draw
--      owned by fewer resources than the page asks for is short too: one long resource can own it all.
--   3. p_visible_ids is the verdict: NULL admits nothing, and it is DISTINCTed, because a repeated id
--      would repeat chunks into count(*) and change the score. p_bound_ids NULL is unbounded.
--   4. An unreadable anchor, or a NULL reader, is an empty stage and never an error.
--   5. Scores aggregate over a resource's full current embedded chunk set, never over the draw.
--   6. The draw's settings are pinned on __temper_ungated_wide_draw's signature and do not follow a
--      new one; the core carries none, because only the draw reads the index. The draw must use it:
--      left to its own costing, the planner prefers reading every vector.
--
-- Needs pgvector 0.8 (hnsw.iterative_scan).
--
-- Additive: two new functions, and one CREATE OR REPLACE at a byte-identical signature and return
-- columns. No DROP, no table, column or index change.

CREATE FUNCTION wide_exhaustive_ceiling() RETURNS int
LANGUAGE sql IMMUTABLE AS $$ SELECT 20000 $$;

COMMENT ON FUNCTION wide_exhaustive_ceiling() IS
'The most chunks an unscoped wide search scores outright. Up to here, reading every eligible vector '
'costs less than an index scan that must discard what the caller cannot see; above it, '
'__temper_ungated_find_wide draws from the index first. A cost choice only: either path answers from '
'the caller''s own eligible resources.';

CREATE FUNCTION __temper_ungated_wide_draw(
    p_eligible_ids uuid[],
    p_emb          vector,
    p_k            int)
RETURNS TABLE (resource_id uuid)
LANGUAGE plpgsql STABLE AS $$
BEGIN
  RETURN QUERY
  -- The ordered scan is the inner query and the membership test the outer one, so the iterative scan
  -- keeps producing until p_k rows have PASSED the test.
  SELECT o.resource_id
    FROM (SELECT c.resource_id
            FROM kb_chunks c
           WHERE c.is_current AND c.embedding IS NOT NULL
           ORDER BY c.embedding <=> p_emb) o
   WHERE o.resource_id IN (SELECT e.id FROM unnest(p_eligible_ids) AS e(id))
   LIMIT p_k;
END;
$$;

COMMENT ON FUNCTION __temper_ungated_wide_draw(uuid[], vector, int) IS
'UNGATED. The resources owning the p_k chunks nearest p_emb among p_eligible_ids, one row per chunk, '
'by iterative HNSW scan. Fewer than p_k rows means the scan stopped at hnsw.max_scan_tuples or the '
'set is smaller than p_k; it does not mean the rest do not match. NULL p_eligible_ids admits nothing. '
'Called only by __temper_ungated_find_wide, which passes a set already narrowed to the verdict.';

CREATE OR REPLACE FUNCTION __temper_ungated_find_wide(
    p_visible_ids   uuid[],
    p_emb           vector,
    p_k             int,
    p_bound_ids     uuid[]  DEFAULT NULL,
    p_anchor_table  varchar DEFAULT NULL,
    p_anchor_id     uuid    DEFAULT NULL,
    p_anchor_reader uuid    DEFAULT NULL,
    p_doc_type      text    DEFAULT NULL,
    p_limit         int     DEFAULT NULL,
    p_offset        int     DEFAULT 0)
RETURNS TABLE (resource_id uuid, vec_norm real)
LANGUAGE plpgsql STABLE AS $$
DECLARE
  v_ids    uuid[];
  v_drawn  uuid[];
  v_owners uuid[];
  v_k      int := greatest(p_k, 1);  -- never 0: the loop below grows it by multiplying
BEGIN
  IF p_emb IS NULL THEN
    RETURN;
  END IF;

  IF p_anchor_id IS NOT NULL
     AND NOT COALESCE(anchor_readable_by_profile(p_anchor_reader, p_anchor_table, p_anchor_id),
                      false) THEN
    RETURN;
  END IF;

  v_ids := ARRAY(
    SELECT DISTINCT v.resource_id
      FROM unnest(p_visible_ids) AS v(resource_id)
      JOIN kb_resources_live r ON r.id = v.resource_id
     WHERE (p_bound_ids IS NULL OR v.resource_id = ANY(p_bound_ids))
       AND (p_anchor_id IS NULL OR EXISTS (
             SELECT 1 FROM kb_resource_homes h
              WHERE h.resource_id = v.resource_id
                AND h.anchor_table = p_anchor_table
                AND h.anchor_id = p_anchor_id))
       AND (p_doc_type IS NULL OR EXISTS (
             SELECT 1 FROM kb_resource_doc_type dt
              WHERE dt.resource_id = v.resource_id AND dt.doc_type = p_doc_type)));

  -- A bound set or an anchor is a SCOPE, and a scope is read whole.
  IF p_anchor_id IS NULL AND p_bound_ids IS NULL
     AND (SELECT count(*) > wide_exhaustive_ceiling()
            FROM (SELECT 1
                    FROM unnest(v_ids) AS e(id)
                    JOIN kb_chunks c ON c.resource_id = e.id AND c.is_current
                   LIMIT wide_exhaustive_ceiling() + 1) counted) THEN
    LOOP
      v_drawn := ARRAY(SELECT d.resource_id FROM __temper_ungated_wide_draw(v_ids, p_emb, v_k) d);
      EXIT WHEN cardinality(v_drawn) < v_k;
      v_owners := ARRAY(SELECT DISTINCT d.id FROM unnest(v_drawn) AS d(id));
      -- A NULL p_limit names no page to fill, so the first full draw is the answer.
      IF cardinality(v_owners) >= COALESCE(p_limit + COALESCE(p_offset, 0), 0) THEN
        v_ids := v_owners;
        EXIT;
      END IF;
      v_k := v_k * 4;
    END LOOP;
  END IF;

  RETURN QUERY
  WITH dists AS MATERIALIZED (
    -- MATERIALIZED so each vector is read once; inlined, MIN and AVG would each fetch it. An
    -- unembedded chunk stays out: it would reach count(*) and change the score, not raise an error.
    SELECT c.resource_id, (c.embedding <=> p_emb) AS dist
      FROM unnest(v_ids) AS e(id)
      JOIN kb_chunks c ON c.resource_id = e.id
     WHERE c.is_current AND c.embedding IS NOT NULL
  ),
  scored AS (
    SELECT d.resource_id AS rid,
           shrunk_best_of_n(MIN(d.dist), AVG(d.dist), count(*)) AS score
      FROM dists d
     GROUP BY d.resource_id
  )
  SELECT s.rid, s.score
    FROM scored s
   ORDER BY s.score DESC, s.rid
   LIMIT p_limit OFFSET p_offset;
END;
$$;

COMMENT ON FUNCTION __temper_ungated_find_wide(
    uuid[], vector, int, uuid[], varchar, uuid, uuid, text, int, int) IS
'UNGATED similarity core: resources scored by shrunk best-of-n cosine proximity to p_emb. Applies NO '
'visibility gate and trusts p_visible_ids as the verdict; NULL admits nothing. Every narrowing is '
'applied before anything is ranked. A scoped call (bound or anchor) scores every eligible resource. '
'An unscoped call does too up to wide_exhaustive_ceiling() chunks, and above it scores the resources '
'owning at least the p_k eligible chunks nearest p_emb, drawing wider when they cannot fill the page. An unreadable anchor of either kind is an empty stage.';

COMMENT ON FUNCTION search_wide(uuid, vector, int, varchar, uuid, text, int, int) IS
'The wide arm of /api/search: resources ordered by vec_norm alone, best first. vec_norm rescales the '
'cosine DISTANCE, which spans [0,2], as 1 - d/2, so it lies in [0,1]; wayfind_region_scores.query_cos '
'rescales the same operator as 1 - d. p_k is in CHUNKS and bounds only the index draw of a large '
'unscoped read; p_limit is in RESOURCES and bounds every answer. Ranks only what the principal can '
'see, scoped or not.';

COMMENT ON FUNCTION query_find_wide(uuid, vector, int, uuid[], varchar, uuid, text, int, int) IS
'The wide find fragment, composable and GATED: computes the caller''s visible set once and hands it to '
'__temper_ungated_find_wide. p_bound_ids NULL means unbounded; {} means bounded to nothing. Bound and '
'anchor are independent: either, both, or neither may be supplied. The index draw carries its own '
'settings on __temper_ungated_wide_draw, which override this function''s hnsw.ef_search.';

-- Load-bearing: hnsw.* settings exist only once the extension's library is loaded in this session,
-- and without that a non-superuser cannot attach them to a function.
DO $$ BEGIN PERFORM '[1,2]'::vector <=> '[1,3]'::vector; END $$;

ALTER FUNCTION __temper_ungated_wide_draw(uuid[], vector, int)
  SET hnsw.ef_search = 400;
ALTER FUNCTION __temper_ungated_wide_draw(uuid[], vector, int)
  SET hnsw.iterative_scan = 'relaxed_order';
-- Before PostgreSQL 18 a disabled path is a cost penalty large enough to trigger JIT, so jit is off.
ALTER FUNCTION __temper_ungated_wide_draw(uuid[], vector, int) SET enable_seqscan = off;
ALTER FUNCTION __temper_ungated_wide_draw(uuid[], vector, int) SET enable_sort = off;
ALTER FUNCTION __temper_ungated_wide_draw(uuid[], vector, int) SET jit = off;

SELECT declare_migration(
    20261227000010,
    'additive',
    'Replaces the body of __temper_ungated_find_wide at an identical signature and return columns, so '
    'an unscoped wide search narrows to the caller''s eligible resources before it ranks. Adds '
    'wide_exhaustive_ceiling() and __temper_ungated_wide_draw(uuid[], vector, int). An older binary '
    'calls the same functions with the same arguments and gets rows of the same shape.'
);
