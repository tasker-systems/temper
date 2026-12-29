-- A wide search page past the caller's last eligible resource is answered empty before any vector is
-- read. The body it replaces (20261227000010) sized its index draw by p_limit + p_offset, so an offset
-- nothing could satisfy widened the draw until it gave up and then scored the whole eligible set to
-- return no rows, and an offset near the int maximum overflowed that sum and raised.
--
-- What a later edit must not break:
--   1. THE OFFSET STAYS IN THE DRAW'S TARGET. A draw sized by p_limit alone is shorter than a later
--      page's offset, and that page comes back empty while resources remain.
--   2. The sum is taken in bigint: both terms reach here as whatever int the caller sent.
--   3. The six rules of 20261227000010 still govern the rest of this body, which is unchanged.
--
-- Additive: one CREATE OR REPLACE at a byte-identical signature and return columns.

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

SELECT declare_migration(
    20261228000010,
    'additive',
    'Replaces the body of __temper_ungated_find_wide at an identical signature and return columns, so '
    'a page past the last eligible resource returns empty before anything is scored. An older binary '
    'calls the same function with the same arguments and gets rows of the same shape.'
);
