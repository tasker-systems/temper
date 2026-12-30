-- The context panorama draws each container (a goal, by default) with how many resources hang from it,
-- and a tray of the resources that hang from none. Three functions walk the context's edges for that,
-- in both directions. The walk joined an edge when either of its ends was the resource reached so far.
-- Postgres can only answer such an OR by comparing every resource reached with every edge. Each edge is
-- now listed from both ends and joined on one column, which can be hashed. 20261117000050 gave
-- `graph_induced_edges`, `graph_region_composition_edges` and `graph_traverse_cogmap_scoped` the same join.
--
-- `graph_context_containers` also counts its walk once, grouped by the container it started from. It
-- read the whole walk again for each container.
--
-- What is reached is unchanged. The walk is a UNION, so an edge listed twice (one from a resource to
-- itself, or two between the same pair) adds nothing. Which edges count, live and visible between two
-- resources of the context, is decided before the walk, and is as it was in 20261117000050.
--
-- `graph_context_residual_members` now answers in id order.
-- Its caller walks on from the first 250, and which came first was left to the plan.
--
-- What a later edit must not break:
--   * `graph_context_residual_counts` and `graph_context_residual_members` are two spellings of one set, so
--     their walks stay the same as each other.
--   * They leave out what the walk reached with NOT EXISTS, which Postgres can always join by hash. It
--     hashes NOT IN only while it expects the walk to fit in memory, and past that size reads the walk
--     again for every resource. No id here is NULL, so the two mean the same.
--
-- Additive: CREATE OR REPLACE at byte-identical signatures and return columns, returning the same rows.

CREATE OR REPLACE FUNCTION graph_context_containers(p_profile uuid, p_context_id uuid, p_container_types text[], p_depth integer)
RETURNS TABLE(id uuid, label text, member_count integer)
LANGUAGE sql
STABLE
AS $$
    WITH RECURSIVE
    ve AS MATERIALIZED (SELECT edge_id AS id FROM edges_visible_to(p_profile)),
    vis AS (SELECT resource_id AS id FROM resources_visible_to(p_profile)),
    doc AS (
        SELECT p.owner_id AS rid, (p.property_value #>> '{}') AS dt
          FROM kb_properties p
         WHERE p.owner_table = 'kb_resources' AND p.property_key = 'doc_type'
           AND NOT p.is_folded
    ),
    ctx AS (  -- context-homed, active, visible. deny-as-absence via the vis join.
        SELECT r.id, r.title, d.dt
          FROM kb_resources r
          JOIN kb_resource_homes h ON h.resource_id = r.id
                                  AND h.anchor_table = 'kb_contexts'
                                  AND h.anchor_id = p_context_id
          JOIN vis v ON v.id = r.id
          LEFT JOIN doc d ON d.rid = r.id
         WHERE r.is_active
    ),
    ie AS (  -- internal edges, both endpoints visible + in-context, edge home readable
        SELECT e.source_id, e.target_id
          FROM kb_edges e
          JOIN ctx s ON s.id = e.source_id
          JOIN ctx t ON t.id = e.target_id
         WHERE e.source_table = 'kb_resources' AND e.target_table = 'kb_resources'
           AND NOT e.is_folded
           AND e.id IN (SELECT id FROM ve)
    ),
    hop AS (  -- each of those edges from either end, so the walk joins on one column
        SELECT ie.source_id AS node_id, ie.target_id AS next_id FROM ie
        UNION ALL
        SELECT ie.target_id, ie.source_id FROM ie
    ),
    containers AS (SELECT c.id, c.title FROM ctx c WHERE c.dt = ANY(p_container_types)),
    reached AS (
        SELECT c.id AS root, c.id AS node_id, 0 AS depth FROM containers c
        UNION
        SELECT r.root, hop.next_id, r.depth + 1
          FROM reached r
          JOIN hop ON hop.node_id = r.node_id
         WHERE r.depth < LEAST(p_depth, 3)
    ),
    sizes AS (  -- every container reaches itself, so each has a row here
        SELECT rr.root, count(DISTINCT rr.node_id)::int - 1 AS members FROM reached rr GROUP BY rr.root
    )
    SELECT c.id,
           c.title AS label,
           s.members
      FROM containers c
      JOIN sizes s ON s.root = c.id;
$$;

CREATE OR REPLACE FUNCTION graph_context_residual_counts(p_profile uuid, p_context_id uuid, p_group_key text, p_container_types text[], p_depth integer)
RETURNS TABLE(group_value text, member_count integer)
LANGUAGE sql
STABLE
AS $$
    WITH RECURSIVE
    ve AS MATERIALIZED (SELECT edge_id AS id FROM edges_visible_to(p_profile)),
    vis AS (SELECT resource_id AS id FROM resources_visible_to(p_profile)),
    doc AS (
        SELECT p.owner_id AS rid, (p.property_value #>> '{}') AS dt
          FROM kb_properties p
         WHERE p.owner_table = 'kb_resources' AND p.property_key = 'doc_type'
           AND NOT p.is_folded
    ),
    ctx AS (
        SELECT r.id, d.dt
          FROM kb_resources r
          JOIN kb_resource_homes h ON h.resource_id = r.id
                                  AND h.anchor_table = 'kb_contexts'
                                  AND h.anchor_id = p_context_id
          JOIN vis v ON v.id = r.id
          LEFT JOIN doc d ON d.rid = r.id
         WHERE r.is_active
    ),
    ie AS (
        SELECT e.source_id, e.target_id
          FROM kb_edges e
          JOIN ctx s ON s.id = e.source_id
          JOIN ctx t ON t.id = e.target_id
         WHERE e.source_table = 'kb_resources' AND e.target_table = 'kb_resources'
           AND NOT e.is_folded
           AND e.id IN (SELECT id FROM ve)
    ),
    hop AS (  -- each of those edges from either end, so the walk joins on one column
        SELECT ie.source_id AS node_id, ie.target_id AS next_id FROM ie
        UNION ALL
        SELECT ie.target_id, ie.source_id FROM ie
    ),
    reached AS (
        SELECT c.id AS node_id, 0 AS depth FROM ctx c WHERE c.dt = ANY(p_container_types)
        UNION
        SELECT hop.next_id, r.depth + 1
          FROM reached r
          JOIN hop ON hop.node_id = r.node_id
         WHERE r.depth < LEAST(p_depth, 3)
    ),
    grp AS (
        SELECT p.owner_id AS rid, (p.property_value #>> '{}') AS gv
          FROM kb_properties p
         WHERE p.owner_table = 'kb_resources' AND p.property_key = p_group_key
           AND NOT p.is_folded
    )
    SELECT COALESCE(g.gv, '(none)') AS group_value, count(*)::int
      FROM ctx c
      LEFT JOIN grp g ON g.rid = c.id
     WHERE NOT EXISTS (SELECT 1 FROM reached d WHERE d.node_id = c.id)
     GROUP BY 1
     ORDER BY 2 DESC;
$$;

CREATE OR REPLACE FUNCTION graph_context_residual_members(p_profile uuid, p_context_id uuid, p_group_key text, p_group_value text, p_container_types text[], p_depth integer)
RETURNS TABLE(id uuid)
LANGUAGE sql
STABLE
AS $$
    -- The member ids behind ONE bucket of graph_context_residual_counts. The two functions are
    -- two spellings of one set, so the exclusion below must be the identical depth-bounded walk
    -- the counts function performs -- NOT a 1-hop neighbor check. A resource two hops from a
    -- container is contained at p_depth >= 2; excluding only direct neighbors would hand the
    -- drill a resource the tray had already classified as contained.
    WITH RECURSIVE
    ve AS MATERIALIZED (SELECT edge_id AS id FROM edges_visible_to(p_profile)),
    vis AS (SELECT resource_id AS id FROM resources_visible_to(p_profile)),
    doc AS (
        SELECT p.owner_id AS rid, (p.property_value #>> '{}') AS dt
          FROM kb_properties p
         WHERE p.owner_table = 'kb_resources' AND p.property_key = 'doc_type'
           AND NOT p.is_folded
    ),
    ctx AS (
        SELECT r.id, d.dt
          FROM kb_resources r
          JOIN kb_resource_homes h ON h.resource_id = r.id
                                  AND h.anchor_table = 'kb_contexts'
                                  AND h.anchor_id = p_context_id
          JOIN vis v ON v.id = r.id
          LEFT JOIN doc d ON d.rid = r.id
         WHERE r.is_active
    ),
    ie AS (
        SELECT e.source_id, e.target_id
          FROM kb_edges e
          JOIN ctx s ON s.id = e.source_id
          JOIN ctx t ON t.id = e.target_id
         WHERE e.source_table = 'kb_resources' AND e.target_table = 'kb_resources'
           AND NOT e.is_folded
           AND e.id IN (SELECT id FROM ve)
    ),
    hop AS (  -- each of those edges from either end, so the walk joins on one column
        SELECT ie.source_id AS node_id, ie.target_id AS next_id FROM ie
        UNION ALL
        SELECT ie.target_id, ie.source_id FROM ie
    ),
    reached AS (
        SELECT c.id AS node_id, 0 AS depth FROM ctx c WHERE c.dt = ANY(p_container_types)
        UNION
        SELECT hop.next_id, r.depth + 1
          FROM reached r
          JOIN hop ON hop.node_id = r.node_id
         WHERE r.depth < LEAST(p_depth, 3)
    ),
    grp AS (
        SELECT p.owner_id AS rid, (p.property_value #>> '{}') AS gv
          FROM kb_properties p
         WHERE p.owner_table = 'kb_resources' AND p.property_key = p_group_key
           AND NOT p.is_folded
    )
    SELECT c.id
      FROM ctx c
      LEFT JOIN grp g ON g.rid = c.id
     WHERE COALESCE(g.gv, '(none)') = p_group_value
       AND NOT EXISTS (SELECT 1 FROM reached d WHERE d.node_id = c.id)
     ORDER BY c.id;
$$;

SELECT declare_migration(
    20261230000060,
    'additive',
    'Replaces the bodies of graph_context_containers, graph_context_residual_counts and graph_context_residual_members at unchanged '
    'signatures. Columns and rows are unchanged, and graph_context_residual_members now has an order, so a binary written for the earlier bodies '
    'reads the same answers.'
);
