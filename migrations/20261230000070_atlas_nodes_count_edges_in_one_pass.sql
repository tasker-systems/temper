-- `graph_atlas_nodes` and `graph_atlas_nodes_cogmap` give, for a list of resources, each one's title,
-- type, home, first text and how many edges it has inside a scope: a team's for the first, a cognitive
-- map's for the second. They counted the edges afresh for each resource, and for each edge searched the
-- whole scope twice. Each now finds every edge touching the listed resources in one pass and counts them
-- together, as `graph_atlas_nodes_visible` does (20261116000000).
--
-- The count is unchanged: live edges the caller may see, between two resources in the scope, with an
-- edge from a resource to itself counted once.
--
-- What a later edit must not break: `inc` is a UNION, never UNION ALL, or an edge from a resource to
-- itself counts twice.
--
-- Additive: CREATE OR REPLACE at byte-identical signatures and return columns, returning the same rows.

CREATE OR REPLACE FUNCTION graph_atlas_nodes(p_profile uuid, p_team uuid, p_ids uuid[])
RETURNS TABLE(id uuid, title text, doc_type text, home text, degree integer, first_chunk text)
LANGUAGE sql
STABLE
AS $$
    WITH scope AS MATERIALIZED (
        SELECT resource_id AS id FROM resources_in_team_scope(p_profile, p_team)
    ),
    ids AS (SELECT DISTINCT unnest(p_ids) AS id),
    e AS MATERIALIZED (
        SELECT e.id, e.source_id, e.target_id
          FROM kb_edges e
          JOIN edges_visible_to(p_profile) ev ON ev.edge_id = e.id
         WHERE e.source_table = 'kb_resources' AND e.target_table = 'kb_resources'
           AND (e.source_id = ANY(p_ids) OR e.target_id = ANY(p_ids))
           AND e.source_id IN (SELECT s.id FROM scope s)
           AND e.target_id IN (SELECT s.id FROM scope s)
    ),
    inc AS (
        SELECT e.id AS edge_id, e.source_id AS node_id FROM e
        UNION
        SELECT e.id, e.target_id FROM e
    ),
    deg AS (SELECT node_id, count(*)::int AS degree FROM inc GROUP BY node_id),
    doc AS (
        SELECT p.owner_id AS rid, (p.property_value #>> '{}') AS dt
        FROM kb_properties p
        WHERE p.owner_table = 'kb_resources' AND p.property_key = 'doc_type' AND NOT p.is_folded
    )
    SELECT r.id, r.title, d.dt AS doc_type, h.home,
           COALESCE(deg.degree, 0) AS degree,
           (SELECT cc.content FROM kb_chunks ch
              JOIN kb_content_blocks b ON b.id = ch.block_id
              JOIN kb_chunk_content cc ON cc.chunk_id = ch.id
             WHERE ch.resource_id = r.id AND ch.is_current AND NOT b.is_folded
             ORDER BY b.seq, ch.chunk_index LIMIT 1) AS first_chunk
    FROM ids
    JOIN scope s   ON s.id = ids.id
    JOIN kb_resources r ON r.id = ids.id AND r.is_active
    LEFT JOIN doc d ON d.rid = r.id
    LEFT JOIN LATERAL (
        SELECT CASE WHEN bool_or(h2.anchor_table = 'kb_cogmaps') THEN 'cogmap' ELSE 'context' END AS home
        FROM kb_resource_homes h2 WHERE h2.resource_id = r.id
    ) h ON true
    LEFT JOIN deg ON deg.node_id = r.id;
$$;

CREATE OR REPLACE FUNCTION graph_atlas_nodes_cogmap(p_profile uuid, p_cogmap uuid, p_ids uuid[])
RETURNS TABLE(id uuid, title text, doc_type text, home text, degree integer, first_chunk text)
LANGUAGE sql
STABLE
AS $$
    WITH scope AS MATERIALIZED (
        SELECT resource_id AS id FROM resources_in_cogmap_scope(p_profile, p_cogmap)
    ),
    ids AS (SELECT DISTINCT unnest(p_ids) AS id),
    e AS MATERIALIZED (
        SELECT e.id, e.source_id, e.target_id
          FROM kb_edges e
          JOIN edges_visible_to(p_profile) ev ON ev.edge_id = e.id
         WHERE e.source_table = 'kb_resources' AND e.target_table = 'kb_resources'
           AND (e.source_id = ANY(p_ids) OR e.target_id = ANY(p_ids))
           AND e.source_id IN (SELECT s.id FROM scope s)
           AND e.target_id IN (SELECT s.id FROM scope s)
    ),
    inc AS (
        SELECT e.id AS edge_id, e.source_id AS node_id FROM e
        UNION
        SELECT e.id, e.target_id FROM e
    ),
    deg AS (SELECT node_id, count(*)::int AS degree FROM inc GROUP BY node_id),
    doc AS (
        SELECT p.owner_id AS rid, (p.property_value #>> '{}') AS dt
        FROM kb_properties p
        WHERE p.owner_table = 'kb_resources' AND p.property_key = 'doc_type' AND NOT p.is_folded
    )
    SELECT r.id, r.title, d.dt AS doc_type, h.home,
           COALESCE(deg.degree, 0) AS degree,
           (SELECT cc.content FROM kb_chunks ch
              JOIN kb_content_blocks b ON b.id = ch.block_id
              JOIN kb_chunk_content cc ON cc.chunk_id = ch.id
             WHERE ch.resource_id = r.id AND ch.is_current AND NOT b.is_folded
             ORDER BY b.seq, ch.chunk_index LIMIT 1) AS first_chunk
    FROM ids
    JOIN scope s   ON s.id = ids.id
    JOIN kb_resources r ON r.id = ids.id AND r.is_active
    LEFT JOIN doc d ON d.rid = r.id
    LEFT JOIN LATERAL (
        SELECT CASE WHEN bool_or(h2.anchor_table = 'kb_cogmaps') THEN 'cogmap' ELSE 'context' END AS home
        FROM kb_resource_homes h2 WHERE h2.resource_id = r.id
    ) h ON true
    LEFT JOIN deg ON deg.node_id = r.id;
$$;

SELECT declare_migration(
    20261230000070,
    'additive',
    'Replaces the bodies of graph_atlas_nodes and graph_atlas_nodes_cogmap at unchanged signatures. Columns and '
    'rows are unchanged, so a binary written for the earlier bodies reads the same answers.'
);
