-- One rule says which edges a reader may see, and it can now be asked about a few edges as well as
-- about all of them. A resource's connections are a handful of rows; answering for those costs the
-- reader's visible set once, whatever the number of edges in the account.
--
-- `_edges_visible(reader, ids, every)` holds the rule. `edges_visible_among(reader, ids)` asks it about
-- the edges named and `edges_visible_to(reader)` about every edge. The rule itself is unchanged: live
-- edge, readable home, both ends readable. The two sets it tests against, readable homes and readable
-- ends, are functions of their own.
--
-- What a later edit must not break:
--   * The set tests stay `(table, id) IN (SELECT …)` joined by top-level ANDs, so Postgres joins to
--     each set. Written as `x IN (set) OR y IN (set)`, a test becomes a filter that Postgres can hash
--     only while it expects the set to fit in memory, and past that size reads the whole set again
--     for every edge.
--   * `edges_visible_to` keeps its answer in a MATERIALIZED CTE. Without it a caller that joins the
--     function can have the whole answer worked out again for each of its own rows.
--   * Asking about every edge is a flag of its own. A list that is NULL or empty names no edge, so a
--     caller whose list came to nothing gets nothing.
--
-- Additive: four new functions, and CREATE OR REPLACE at an unchanged signature returning the same rows.

CREATE FUNCTION edge_homes_readable_by(p_profile uuid)
RETURNS TABLE(home_table text, home_id uuid)
LANGUAGE sql
STABLE
AS $$
    WITH reachable_teams AS (
        SELECT team_id FROM profile_reachable_teams(p_profile)
    )
    SELECT 'kb_cogmaps'::text, tc.cogmap_id
      FROM kb_team_cogmaps tc
      JOIN reachable_teams rt ON rt.team_id = tc.team_id
    UNION
    SELECT 'kb_cogmaps', g.subject_id
      FROM kb_access_grants g
     WHERE g.subject_table = 'kb_cogmaps' AND g.can_read
       AND ( (g.principal_table = 'kb_profiles' AND g.principal_id = p_profile)
          OR (g.principal_table = 'kb_teams'
                AND g.principal_id IN (SELECT team_id FROM reachable_teams)) )
    UNION
    SELECT 'kb_contexts', c.context_id FROM contexts_readable_by(p_profile) c;
$$;

COMMENT ON FUNCTION edge_homes_readable_by(uuid) IS
'Every context and cognitive map the reader may read, as (table, id): the homes an edge or a blob can
have. The set form of anchor_readable_by_profile.';

CREATE FUNCTION edge_ends_readable_by(p_profile uuid)
RETURNS TABLE(end_table text, end_id uuid)
LANGUAGE sql
STABLE
AS $$
    WITH homes AS MATERIALIZED (
        SELECT h.home_table, h.home_id FROM edge_homes_readable_by(p_profile) h
    )
    SELECT 'kb_resources'::text, v.resource_id FROM resources_visible_to(p_profile) v
    UNION ALL
    SELECT h.home_table, h.home_id FROM homes h WHERE h.home_table = 'kb_cogmaps'
    UNION ALL
    -- Home by home, so the cost follows the reader's homes and not every blob there is.
    SELECT 'kb_blobs', b.id
      FROM homes h
     CROSS JOIN LATERAL (
        SELECT b0.id
          FROM kb_blobs b0
         WHERE b0.home_table = h.home_table
           AND b0.home_id = h.home_id
           AND b0.content_type IS NOT NULL
        OFFSET 0
     ) b;
$$;

COMMENT ON FUNCTION edge_ends_readable_by(uuid) IS
'Everything the reader may read that an edge can start or end at, as (table, id): the resources in
resources_visible_to, the readable cognitive maps, and the blobs that have content and a readable home.
The set form of endpoint_readable_by_profile: a row is here exactly when that function says yes.';

CREATE FUNCTION _edges_visible(p_profile uuid, p_edge_ids uuid[], p_every boolean)
RETURNS TABLE(edge_id uuid)
LANGUAGE sql
STABLE
AS $$
    WITH homes AS MATERIALIZED (
        SELECT h.home_table, h.home_id FROM edge_homes_readable_by(p_profile) h
    ),
    ends AS MATERIALIZED (
        SELECT r.end_table, r.end_id FROM edge_ends_readable_by(p_profile) r
    ),
    -- Two arms so that a named few are read by primary key. Exactly one arm has rows.
    asked AS (
        SELECT e.id, e.home_anchor_table, e.home_anchor_id,
               e.source_table, e.source_id, e.target_table, e.target_id
          FROM kb_edges e
         WHERE p_every AND NOT e.is_folded
        UNION ALL
        SELECT e.id, e.home_anchor_table, e.home_anchor_id,
               e.source_table, e.source_id, e.target_table, e.target_id
          FROM kb_edges e
         WHERE NOT p_every AND e.id = ANY(p_edge_ids) AND NOT e.is_folded
    )
    SELECT a.id
      FROM asked a
     WHERE (a.home_anchor_table::text, a.home_anchor_id) IN (SELECT h.home_table, h.home_id FROM homes h)
       AND (a.source_table::text, a.source_id) IN (SELECT r.end_table, r.end_id FROM ends r)
       AND (a.target_table::text, a.target_id) IN (SELECT r.end_table, r.end_id FROM ends r);
$$;

COMMENT ON FUNCTION _edges_visible(uuid, uuid[], boolean) IS
'The one definition of edge visibility: the edge is live, its home context or cognitive map is
readable, and both ends are readable (a resource in resources_visible_to, a readable cognitive map, or
a blob that has content and a readable home). Asks about every edge when p_every, otherwise about those
in p_edge_ids. Call edges_visible_among or edges_visible_to.';

CREATE FUNCTION edges_visible_among(p_profile uuid, p_edge_ids uuid[])
RETURNS TABLE(edge_id uuid)
LANGUAGE sql
STABLE
AS $$
    SELECT v.edge_id FROM _edges_visible(p_profile, p_edge_ids, false) v;
$$;

COMMENT ON FUNCTION edges_visible_among(uuid, uuid[]) IS
'Which of the edges named in p_edge_ids the reader may see. A NULL or empty list names none. Use this
for the edges of one resource, blob or edge id, and edges_visible_to for the reader''s whole set.';

CREATE OR REPLACE FUNCTION edges_visible_to(p_profile uuid)
RETURNS TABLE(edge_id uuid)
LANGUAGE sql
STABLE
AS $$
    WITH visible AS MATERIALIZED (
        SELECT v.edge_id FROM _edges_visible(p_profile, NULL, true) v
    )
    SELECT edge_id FROM visible;
$$;

COMMENT ON FUNCTION edges_visible_to(uuid) IS
'Every edge the reader may see, worked out once per use. A read about the edges of one resource, blob or
edge id should ask edges_visible_among for those instead.';

SELECT declare_migration(
    20261230000010,
    'additive',
    'Adds edges_visible_among, the rule it shares with edges_visible_to and the two sets that rule reads. The signature, columns and rows '
    'of edges_visible_to are unchanged, so a binary written for the earlier body reads the same answers.'
);
