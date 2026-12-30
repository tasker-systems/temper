-- The follow-from walk gathers the edges whose two ends are both in the reader's visible set. It now
-- looks each end up in that set. It used to join the set in, and Postgres, which cannot know how many
-- ids an array argument holds, planned for a few and compared every edge with every visible id.
--
-- The body is 20261119000010's with those two joins made lookups, and the set they look in built
-- through an array. The rule is unchanged: a live edge between two resources, both in `p_visible_ids`
-- (and in `p_bound_ids` when given), whose home the reader may read.
--
-- `the_walk_looks_its_ends_up_in_the_visible_set` reads the plan.
--
-- Additive: CREATE OR REPLACE at a byte-identical signature and return columns, returning the same rows.

CREATE OR REPLACE FUNCTION __temper_ungated_follow_from_homed(
    p_visible_ids     uuid[],
    p_seed_ids        uuid[],
    p_depth           int,
    p_gamma           double precision,
    p_edge_kinds      text[],
    p_labels          text[],
    p_bound_ids       uuid[],
    p_limit           int,
    p_edge_properties jsonb,
    p_offset          int,
    p_anchor_reader   uuid)
RETURNS TABLE (resource_id uuid, graph_score real, via jsonb)
LANGUAGE sql STABLE AS $$
  WITH RECURSIVE
  predicates AS (
    SELECT * FROM _temper_property_predicates_parse(p_edge_properties)
  ),
  -- Built through an array so that Postgres always expects few rows here, and so always hashes the
  -- lookups below. When it knows how long `p_visible_ids` is, it stops hashing a set it expects not to
  -- fit in memory.
  admitted AS (
    SELECT unnest(ARRAY(
      SELECT v.id
        FROM unnest(p_visible_ids) AS v(id)
       WHERE p_bound_ids IS NULL
          OR EXISTS (SELECT 1 FROM unnest(p_bound_ids) AS b(id) WHERE b.id = v.id)
    )) AS id
  ),
  cand AS MATERIALIZED (
    SELECT e.id AS edge_id, e.source_id, e.target_id, e.weight,
           e.home_anchor_table, e.home_anchor_id
      FROM kb_edges e
     -- `IS TRUE` keeps each test a hashed lookup into `admitted`. Without it Postgres makes the test a
     -- join, expects the array to hold a handful of ids, and compares every edge with every id.
     WHERE (e.source_id IN (SELECT a.id FROM admitted a)) IS TRUE
       AND (e.target_id IN (SELECT a.id FROM admitted a)) IS TRUE
       AND e.source_table = 'kb_resources' AND e.target_table = 'kb_resources'
       AND NOT e.is_folded
       AND (p_edge_kinds IS NULL OR array_length(p_edge_kinds, 1) IS NULL
            OR e.edge_kind::text = ANY(p_edge_kinds))
       AND (p_labels IS NULL OR array_length(p_labels, 1) IS NULL
            OR e.label = ANY(p_labels))
       AND (p_edge_properties IS NULL OR (
             jsonb_typeof(p_edge_properties) = 'array'
             AND NOT EXISTS (
               SELECT 1 FROM predicates q
                WHERE NOT EXISTS (
                  SELECT 1 FROM kb_edge_properties ep
                   WHERE ep.edge_id = e.id
                     AND ep.property_key = q.property_key
                     AND _temper_property_op_match(q.op, q.vals, q.direction, q.bound, ep.property_value)))))
  ),
  homes AS MATERIALIZED (
    SELECT DISTINCT c.home_anchor_table, c.home_anchor_id FROM cand c
  ),
  readable_contexts AS MATERIALIZED (
    SELECT rc.context_id FROM contexts_readable_by(p_anchor_reader) rc
     WHERE p_anchor_reader IS NOT NULL
       AND EXISTS (SELECT 1 FROM homes h WHERE h.home_anchor_table = 'kb_contexts')
  ),
  readable_homes AS MATERIALIZED (
    SELECT h.home_anchor_table, h.home_anchor_id
      FROM homes h
     WHERE p_anchor_reader IS NOT NULL
       AND ( (h.home_anchor_table = 'kb_contexts'
                AND h.home_anchor_id IN (SELECT context_id FROM readable_contexts))
          OR (h.home_anchor_table = 'kb_cogmaps'
                AND cogmap_readable_by_profile(p_anchor_reader, h.home_anchor_id)) )
  ),
  adj AS (
    SELECT c.edge_id, c.source_id, c.target_id, c.weight
      FROM cand c
      JOIN readable_homes rh
        ON rh.home_anchor_table = c.home_anchor_table
       AND rh.home_anchor_id = c.home_anchor_id
  ),
  -- Undirected adjacency: both orientations once, so `walk` joins plainly and the duplicated LATERAL
  -- disappears. The edge's own source/target are recovered at the end by joining `kb_edges` on the
  -- edge ID carried through the recursion — one column instead of five.
  undirected AS (
    SELECT adj.source_id AS from_node, adj.target_id AS to_node,
           adj.weight, adj.edge_id
      FROM adj
    UNION ALL
    SELECT adj.target_id AS from_node, adj.source_id AS to_node,
           adj.weight, adj.edge_id
      FROM adj
  ),
  walk AS (
    SELECT s.id AS node, 1.0::double precision AS score, 0 AS hop, ARRAY[s.id] AS path,
           s.id AS seed_id,
           NULL::uuid AS e_id
      FROM unnest(p_seed_ids) AS s(id)
     WHERE EXISTS (SELECT 1 FROM admitted a WHERE a.id = s.id)
    UNION ALL
    SELECT u.to_node, w.score * p_gamma * u.weight, w.hop + 1, w.path || u.to_node,
           w.seed_id, u.edge_id
      FROM walk w
      JOIN undirected u ON u.from_node = w.node
     -- Two conjuncts, not `LEAST(p_depth, 3)`: LEAST ignores a NULL, so a NULL depth would walk three
     -- hops instead of none.
     WHERE w.hop < p_depth
       AND w.hop < 3
       AND NOT u.to_node = ANY(w.path)
  ),
  -- The ORDER BY is the total order the OFFSET needs; it predates paging and is untouched. Pages
  -- tile exactly within one snapshot — never across two, since each page is its own statement.
  ranked AS (
    SELECT w.node, MAX(w.score)::real AS graph_score
      FROM walk w
     WHERE w.hop > 0
     GROUP BY w.node
     ORDER BY MAX(w.score) DESC, w.node
     LIMIT p_limit
    OFFSET p_offset
  )
  SELECT r.node, r.graph_score,
         -- Every parent, deduplicated at the EDGE grain: the edge ID is a 1:1 handle for the
         -- (source, target, kind, label, polarity) tuple, so DISTINCT on the jsonb object and
         -- DISTINCT on e_id are the same set. Joining `kb_edges` here is a PK lookup.
         (SELECT jsonb_agg(DISTINCT jsonb_build_object(
                   'seed_id',   w.seed_id,
                   'source_id', e.source_id,
                   'target_id', e.target_id,
                   'edge_kind', e.edge_kind::text,
                   'label',     e.label,
                   'polarity',  e.polarity::text))
            FROM walk w
            JOIN kb_edges e ON e.id = w.e_id
           WHERE w.node = r.node AND w.hop > 0)
    FROM ranked r
   ORDER BY r.graph_score DESC, r.node;
$$;

SELECT declare_migration(
    20261230000030,
    'additive',
    'Replaces two joins to the visible-id array in __temper_ungated_follow_from_homed with hashed lookups. '
    'Same signature, rows, scores and order, so a binary written for the earlier body reads the same '
    'answers.'
);
