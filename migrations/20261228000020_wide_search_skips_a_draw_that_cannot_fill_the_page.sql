-- An unscoped wide search draws from the index only when the caller has more eligible resources than
-- the page reaches. The body it replaces (20261228000010) decided by chunk count alone, so a caller
-- with a few very long resources had the draw widened until it gave up, and then the whole eligible
-- set was scored after all.
--
-- The answer is the same row for row. When the eligible resources number p_limit + p_offset or fewer,
-- the loop can end only by naming every one of them or by falling through, and both score the whole
-- set.
--
-- What a later edit must not break:
--   1. A NULL p_limit names no page, so it still draws. Left bare, the comparison would be NULL and
--      the draw would never run for such a call.
--   2. The sum is taken in bigint, as in the loop below it.
--   3. The rules of 20261227000010 and 20261228000010 still govern the rest of this body, which is
--      unchanged.
--
-- Additive: one CREATE OR REPLACE at a byte-identical signature and return columns, and two COMMENTs.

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

  -- There are never more scored resources than eligible ones, so this page is empty at any score.
  IF p_offset >= cardinality(v_ids) THEN
    RETURN;
  END IF;

  -- A bound set or an anchor is a SCOPE, and a scope is read whole. So is a set no larger than the
  -- page reaches: a draw must name all of it or give up, and either way all of it is scored.
  IF p_anchor_id IS NULL AND p_bound_ids IS NULL
     AND (p_limit IS NULL OR cardinality(v_ids) > p_limit::bigint + COALESCE(p_offset, 0))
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
      IF cardinality(v_owners) >= COALESCE(p_limit::bigint + COALESCE(p_offset, 0), 0) THEN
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
'An unscoped call does too up to wide_exhaustive_ceiling() chunks, or when the page reaches every '
'eligible resource. Otherwise it scores the resources owning about the p_k eligible chunks nearest '
'p_emb, drawing wider when they cannot fill the page and scoring every eligible resource when the '
'draw gives up, so a later page can be ranked from more than an earlier one. An unreadable anchor of either kind is an empty stage.';

COMMENT ON FUNCTION wide_exhaustive_ceiling() IS
'The most chunks an unscoped wide search scores outright whatever the page. Up to here, reading every '
'eligible vector costs less than an index scan that must discard what the caller cannot see; above '
'it, __temper_ungated_find_wide draws from the index first, unless the page reaches every eligible '
'resource. A cost choice only: either path answers from the caller''s own eligible resources.';

SELECT declare_migration(
    20261228000020,
    'additive',
    'Replaces the body of __temper_ungated_find_wide at an identical signature and return columns, so '
    'an unscoped search whose page reaches every eligible resource scores them without an index draw. '
    'The answers do not change. An older binary calls the same function with the same arguments and '
    'gets rows of the same shape.'
);
