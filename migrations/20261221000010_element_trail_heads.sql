-- The newest event position of many graph elements in one statement: element_trail_heads answers,
-- for each node (resource) and edge it is handed, the last event the element trail would show the
-- reader (element_trail_node / element_trail_edge, ordered by event id), or no row.
--
-- It exists so a caller that pins hundreds of elements by their newest event id makes one call
-- instead of one trail read per element. It is set-based: the reader's visible set
-- (resources_visible_to, which gates nodes and edges' resource endpoints alike), the public_within
-- arm and the membership set are each computed once per statement, not once per element, and every
-- event arm is an indexed lookup keyed by the element.
--
-- What a later edit must not break:
--   1. THE ANSWER IS THE LAST ROW OF THE SINGLE TRAIL. Per element, the row is max(event_id) of
--      element_trail_node(p_profile, id) or element_trail_edge(p_profile, id), and no row when that
--      trail is empty. The gates and filters below are those two functions' (20261120000010 for
--      nodes, 20261117000030 for edges), restated over sets: resources_visible_to for a node; for a
--      node read only through public_within, only events produced in a live, non-intake context of
--      the team that owns the node's home; for an edge, its home readable AND both endpoints
--      readable (endpoint_readable_by_profile, whose kb_resources arm, membership in
--      resources_visible_to, is answered from the one visible set); domain events only, never
--      webhook_received. A change to either trail function, or to endpoint_readable_by_profile's
--      kb_resources arm, changes this one in the same migration. assert_heads_match_trails
--      (tests/e2e element_trail_sql_test.rs) and public_within_test.rs hold the parity.
--   2. Unreadable and absent are the same answer: no row. Nothing here may tell them apart.
--   3. The membership set is scanned only when some requested node is opened by public_within to
--      the reader, as in the single node trail (the EXISTS one-time filter on membership).
--
-- Additive: one new function. No table, column, index or existing function changes.

CREATE FUNCTION public.element_trail_heads(p_profile uuid, p_nodes uuid[], p_edges uuid[])
 RETURNS TABLE(element_kind text, element_id uuid, event_id uuid, kind text, occurred_at timestamp with time zone)
 LANGUAGE sql
 STABLE
AS $function$
    WITH requested_edges AS MATERIALIZED (
        SELECT edg.id, edg.home_anchor_table, edg.home_anchor_id,
               edg.source_table, edg.source_id, edg.target_table, edg.target_id
          FROM kb_edges edg
         WHERE edg.id = ANY (p_edges)
    ),
    -- The reader's visible resources among the requested nodes and the requested edges' resource
    -- endpoints: resources_visible_to, computed once for the whole call.
    visible AS MATERIALIZED (
        SELECT DISTINCT v.resource_id
          FROM resources_visible_to(p_profile) v
         WHERE v.resource_id = ANY (p_nodes)
            OR v.resource_id IN (SELECT re.source_id FROM requested_edges re
                                  WHERE re.source_table = 'kb_resources'
                                 UNION ALL
                                 SELECT re.target_id FROM requested_edges re
                                  WHERE re.target_table = 'kb_resources')
    ),
    readable AS MATERIALIZED (
        SELECT vi.resource_id FROM visible vi WHERE vi.resource_id = ANY (p_nodes)
    ),
    opened AS MATERIALIZED (
        SELECT a.resource_id
          FROM resources_public_within(p_profile) a
         WHERE a.resource_id IN (SELECT r.resource_id FROM readable r)
    ),
    membership AS MATERIALIZED (
        SELECT m.resource_id
          FROM resources_visible_by_membership(p_profile) m
         WHERE EXISTS (SELECT 1 FROM opened)
           AND m.resource_id IN (SELECT o.resource_id FROM opened o)
    ),
    public_only AS MATERIALIZED (
        SELECT o.resource_id FROM opened o
        EXCEPT
        SELECT m.resource_id FROM membership m
    ),
    node_events AS (
        -- `producing_anchor_table IS NOT NULL` on every arm, as in element_trail_node.
        SELECT r.resource_id AS element_id, ev.id AS ev_id
          FROM readable r
          JOIN kb_events ev ON (ev.payload ->> 'resource_id')::uuid = r.resource_id
         WHERE ev.producing_anchor_table IS NOT NULL
        UNION
        SELECT r.resource_id, ev.id
          FROM readable r
          JOIN kb_events ev ON (ev.payload -> 'owner' ->> 'id')::uuid = r.resource_id
         WHERE ev.payload -> 'owner' ->> 'table' = 'kb_resources'
           AND ev.producing_anchor_table IS NOT NULL
        UNION
        SELECT r.resource_id, ev.id
          FROM readable r
          JOIN kb_content_blocks b ON b.resource_id = r.resource_id
          JOIN kb_events ev ON (ev.payload ->> 'block_id')::uuid = b.id
         WHERE ev.producing_anchor_table IS NOT NULL
    ),
    node_heads AS (
        SELECT DISTINCT ON (ne.element_id)
               'node'::text AS element_kind, ne.element_id, ev.id AS event_id, et.name AS kind,
               ev.occurred_at
          FROM node_events ne
          JOIN kb_events ev ON ev.id = ne.ev_id
          JOIN kb_event_types et ON et.id = ev.event_type_id
          JOIN kb_entities en ON en.id = ev.emitter_entity_id
         WHERE et.category = 'domain'
           AND et.name <> 'webhook_received'
           AND ( NOT EXISTS (SELECT 1 FROM public_only po WHERE po.resource_id = ne.element_id)
              OR ( ev.producing_anchor_table = 'kb_contexts'
               AND EXISTS (SELECT 1
                             FROM kb_resource_homes h
                             JOIN kb_contexts hc
                               ON h.anchor_table = 'kb_contexts' AND hc.id = h.anchor_id
                              AND hc.owner_table = 'kb_teams'
                             JOIN kb_contexts pc
                               ON pc.owner_table = 'kb_teams' AND pc.owner_id = hc.owner_id
                            WHERE h.resource_id = ne.element_id
                              AND pc.id = ev.producing_anchor_id AND pc.is_active
                              AND NOT EXISTS (SELECT 1 FROM kb_connections k
                                               WHERE k.home_context_id = pc.id)) ) )
         ORDER BY ne.element_id, ev.id DESC
    ),
    -- endpoint_readable_by_profile per endpoint, its kb_resources arm (membership in
    -- resources_visible_to) answered from `visible` rather than by a fresh visible-set scan per
    -- call; every other endpoint table goes to the function itself.
    gated_edges AS MATERIALIZED (
        SELECT re.id
          FROM requested_edges re
         WHERE anchor_readable_by_profile(p_profile, re.home_anchor_table, re.home_anchor_id)
           AND CASE WHEN re.source_table = 'kb_resources'
                    THEN re.source_id IN (SELECT vi.resource_id FROM visible vi)
                    ELSE endpoint_readable_by_profile(p_profile, re.source_table, re.source_id)
               END
           AND CASE WHEN re.target_table = 'kb_resources'
                    THEN re.target_id IN (SELECT vi.resource_id FROM visible vi)
                    ELSE endpoint_readable_by_profile(p_profile, re.target_table, re.target_id)
               END
    ),
    edge_events AS (
        SELECT g.id AS element_id, ev.id AS ev_id
          FROM gated_edges g
          JOIN kb_events ev ON (ev.payload ->> 'edge_id')::uuid = g.id
         WHERE ev.producing_anchor_table IS NOT NULL
        UNION
        SELECT g.id, ev.id
          FROM gated_edges g
          JOIN kb_events ev ON (ev.payload -> 'owner' ->> 'id')::uuid = g.id
         WHERE ev.payload -> 'owner' ->> 'table' = 'kb_edges'
           AND ev.producing_anchor_table IS NOT NULL
        UNION
        SELECT g.id, ph.event_id
          FROM gated_edges g
          CROSS JOIN LATERAL _edge_phantom_reassertions(g.id) ph
    ),
    edge_heads AS (
        SELECT DISTINCT ON (ee.element_id)
               'edge'::text AS element_kind, ee.element_id, ev.id AS event_id, et.name AS kind,
               ev.occurred_at
          FROM edge_events ee
          JOIN kb_events ev ON ev.id = ee.ev_id
          JOIN kb_event_types et ON et.id = ev.event_type_id
          JOIN kb_entities en ON en.id = ev.emitter_entity_id
         WHERE et.category = 'domain'
           AND et.name <> 'webhook_received'
         ORDER BY ee.element_id, ev.id DESC
    )
    SELECT nh.element_kind, nh.element_id, nh.event_id, nh.kind, nh.occurred_at FROM node_heads nh
    UNION ALL
    SELECT eh.element_kind, eh.element_id, eh.event_id, eh.kind, eh.occurred_at FROM edge_heads eh;
$function$;

COMMENT ON FUNCTION element_trail_heads(uuid, uuid[], uuid[]) IS
$c$For each node in p_nodes and edge in p_edges, the newest event (by id) of the element trail
element_trail_node / element_trail_edge would show p_profile, with its event-type name and time; no
row for an element whose trail would be empty, whether it is unreadable, absent, or has no event the
reader may see. One row per distinct element, whatever the duplicates in the arrays. The reader's
visible set is computed once per call, not once per element.$c$;

SELECT declare_migration(
    20261221000010,
    'additive',
    'Adds element_trail_heads(uuid, uuid[], uuid[]), a STABLE SQL function answering the newest '
    'event of each requested node and edge under the same gates as element_trail_node and '
    'element_trail_edge, for the batch position read. No table, column, index or existing function '
    'changes; an older binary never calls it.'
);
