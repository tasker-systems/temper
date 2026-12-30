-- The context change feed and the context cursor test the ends of an edge event against the reader's
-- visible set. Each test is now one hashed lookup, so an event costs the same whatever the reader can
-- see. It used to read the whole set again for each edge event once that set was large.
--
-- Both bodies are 20261117000040's with that one CTE, `vis`, written another way. It holds the same ids.
-- The two still state one predicate, and the feed's own witness still pins them to the same answer.
-- "Item N" and "Cost" in the bodies' comments are the sections of 20261117000040 and 20261117000020.
--
-- `vis` is worked out at most once per read, and only when an edge event with a resource end is met.
--
-- Additive: CREATE OR REPLACE at byte-identical signatures and return types, returning the same rows.

CREATE OR REPLACE FUNCTION context_changes_after(
    p_profile uuid, p_context uuid,
    p_after_xact xid8, p_after_seq bigint,
    p_limit int, p_kinds text[] DEFAULT NULL
) RETURNS jsonb LANGUAGE sql STABLE AS $$
    WITH gate AS (
        SELECT context_readable_by_profile(p_profile, p_context) AS ok,
               pg_snapshot_xmin(pg_current_snapshot())          AS h
    ),
    bound AS (
        SELECT CASE WHEN p_limit BETWEEN 1 AND 1000 THEN p_limit
                    ELSE (SELECT NULL::int WHERE _feed_refuse_limit(p_limit)) END AS n
    ),
    -- Read only when an edge subject's endpoint is a resource; at most once per read.
    vis AS MATERIALIZED (
        -- Through an array, so Postgres expects few rows and looks an edge's ends up by hash. Read
        -- directly, a large set is expected not to fit in memory and is scanned again per event.
        SELECT unnest(ARRAY(SELECT v.resource_id FROM resources_visible_to(p_profile) v)) AS resource_id
    ),
    page AS (
        SELECT e.xact_id, e.seq, e.emitter_entity_id, e.occurred_at, e.correlation_id,
               sk.kind, subj.t, subj.id, subj.block
          -- The scan budget: at most _feed_scan_budget() of the context's events past the position,
          -- whatever is withheld among them (see item 3).
          FROM (SELECT e0.*
                  FROM kb_events e0
                  CROSS JOIN gate g0
                 WHERE g0.ok
                   AND p_after_xact IS NOT NULL
                   AND e0.producing_anchor_table = 'kb_contexts'
                   AND e0.producing_anchor_id = p_context
                   AND e0.xact_id IS NOT NULL
                   AND e0.xact_id < g0.h
                   AND (e0.xact_id, e0.seq) > (p_after_xact, coalesce(p_after_seq, 0))
                 ORDER BY e0.xact_id, e0.seq
                 LIMIT _feed_scan_budget()) e
          JOIN kb_event_types et ON et.id = e.event_type_id
          -- The subject as the payload names it (20261117000000's derivation, unchanged).
          CROSS JOIN LATERAL (
              SELECT CASE
                         WHEN e.payload->'owner' ? 'table' THEN e.payload->'owner'->>'table'
                         WHEN _feed_uuid(e.payload->>'resource_id') IS NOT NULL THEN 'kb_resources'
                         WHEN _feed_uuid(e.payload->>'edge_id') IS NOT NULL THEN 'kb_edges'
                         WHEN _feed_uuid(e.payload->>'block_id') IS NOT NULL THEN 'kb_content_blocks'
                         WHEN _feed_uuid(e.payload->>'blob_id') IS NOT NULL THEN 'kb_blobs'
                         ELSE 'kb_contexts'
                     END AS t,
                     CASE
                         WHEN e.payload->'owner' ? 'table' THEN _feed_uuid(e.payload->'owner'->>'id')
                         WHEN _feed_uuid(e.payload->>'resource_id') IS NOT NULL THEN _feed_uuid(e.payload->>'resource_id')
                         WHEN _feed_uuid(e.payload->>'edge_id') IS NOT NULL THEN _feed_uuid(e.payload->>'edge_id')
                         WHEN _feed_uuid(e.payload->>'block_id') IS NOT NULL THEN _feed_uuid(e.payload->>'block_id')
                         WHEN _feed_uuid(e.payload->>'blob_id') IS NOT NULL THEN _feed_uuid(e.payload->>'blob_id')
                         ELSE p_context
                     END AS id
          ) raw
          -- A block's subject is its resource, and the block rides beside it (item 3).
          CROSS JOIN LATERAL (
              SELECT CASE WHEN raw.t = 'kb_content_blocks' THEN 'kb_resources' ELSE raw.t END AS t,
                     CASE WHEN raw.t = 'kb_content_blocks'
                          THEN (SELECT b.resource_id FROM kb_content_blocks b WHERE b.id = raw.id)
                          ELSE raw.id END AS id,
                     CASE WHEN raw.t = 'kb_content_blocks' THEN raw.id
                          -- block_created nests its block (payloads::BlockCreated).
                          WHEN raw.t = 'kb_resources'
                          THEN coalesce(_feed_uuid(e.payload->>'block_id'),
                                        _feed_uuid(e.payload#>>'{block,block_id}'))
                     END AS block
          ) subj
          -- The kind it is served as, if any (items 1, 5, 6).
          CROSS JOIN LATERAL (SELECT _feed_served_kind(et.name, e.xact_id, e.payload,
                                                  e.producing_anchor_table, e.producing_anchor_id) AS kind) sk
         WHERE e.category = 'domain'
           -- Only a subject the feed knows how to name (item 4).
           AND subj.t IN ('kb_resources', 'kb_edges', 'kb_blobs', 'kb_contexts')
           AND subj.id IS NOT NULL
           AND sk.kind IS NOT NULL
           AND (p_kinds IS NULL OR sk.kind = ANY (p_kinds))
           AND NOT _event_is_admin_act(et.name, e.correlation_id, e.emitter_entity_id, e.xact_id)
           AND (subj.t IS DISTINCT FROM 'kb_edges' OR EXISTS (
                   SELECT 1
                     FROM (
                       -- The edge's row. The home is the context the gate admitted; it bounds
                       -- the lookup to this context's edges.
                       SELECT ed.source_table AS st, ed.source_id AS si,
                              ed.target_table AS tt, ed.target_id AS ti
                         FROM kb_edges ed
                        WHERE ed.id = subj.id
                          AND ed.home_anchor_table = 'kb_contexts'
                          AND ed.home_anchor_id = p_context
                       UNION ALL
                       -- A re-assertion names an id with no row (see item 1): its own source,
                       -- target and home are the existing edge's, so they are tested instead.
                       SELECT e.payload#>>'{source,table}', _feed_uuid(e.payload#>>'{source,id}'),
                              e.payload#>>'{target,table}', _feed_uuid(e.payload#>>'{target,id}')
                        WHERE et.name = 'relationship_asserted'
                          AND e.payload#>>'{home,table}' = 'kb_contexts'
                          AND _feed_uuid(e.payload#>>'{home,id}') = p_context
                          AND NOT EXISTS (SELECT 1 FROM kb_edges ed2 WHERE ed2.id = subj.id)
                     ) ends
                    WHERE CASE ends.st
                              WHEN 'kb_resources' THEN ends.si IN (SELECT resource_id FROM vis)
                              ELSE endpoint_readable_by_profile(p_profile, ends.st, ends.si)
                          END
                      AND CASE ends.tt
                              WHEN 'kb_resources' THEN ends.ti IN (SELECT resource_id FROM vis)
                              ELSE endpoint_readable_by_profile(p_profile, ends.tt, ends.ti)
                          END
                   -- Keeps the lookup a per-event key probe (see Cost above).
                   OFFSET 0))
         ORDER BY e.xact_id, e.seq
         LIMIT (SELECT n + 1 FROM bound)
    ),
    -- The last event the budget reaches, when the context has that many past the position. Read
    -- only when the page did not fill.
    cut AS (
        SELECT e.xact_id, e.seq
          FROM kb_events e
          CROSS JOIN gate g
         WHERE g.ok
           AND p_after_xact IS NOT NULL
           AND e.producing_anchor_table = 'kb_contexts'
           AND e.producing_anchor_id = p_context
           AND e.xact_id IS NOT NULL
           AND e.xact_id < g.h
           AND (e.xact_id, e.seq) > (p_after_xact, coalesce(p_after_seq, 0))
         ORDER BY e.xact_id, e.seq
         OFFSET _feed_scan_budget() - 1
         LIMIT 1
    ),
    numbered AS (
        SELECT p.*, row_number() OVER (ORDER BY p.xact_id, p.seq) AS rn FROM page p
    ),
    served AS (
        SELECT n.* FROM numbered n WHERE n.rn <= (SELECT b.n FROM bound b)
    ),
    shaped AS (
        SELECT s.rn, s.xact_id, s.seq,
               jsonb_strip_nulls(jsonb_build_object(
                   'position',    jsonb_build_object('xact', s.xact_id::text, 'seq', s.seq),
                   'kind',        s.kind,
                   'subject',     jsonb_build_object('table', s.t, 'id', s.id),
                   'block',       s.block,
                   'actor',       s.emitter_entity_id,
                   'occurred_at', s.occurred_at,
                   'act',         s.correlation_id
               )) AS entry
          FROM served s
    ),
    last_served AS (
        SELECT xact_id, seq FROM shaped ORDER BY rn DESC LIMIT 1
    )
    SELECT CASE WHEN NOT g.ok THEN NULL ELSE jsonb_build_object(
        'entries',  coalesce((SELECT jsonb_agg(entry ORDER BY rn) FROM shaped), '[]'::jsonb),
        'has_more', (SELECT count(*) FROM page) > (SELECT b.n FROM bound b)
                    OR EXISTS (SELECT 1 FROM cut),
        'through',  (
            SELECT jsonb_build_object('xact', t.x::text, 'seq', t.s)
              FROM (
                  SELECT CASE WHEN (SELECT count(*) FROM page) > (SELECT b.n FROM bound b)
                              THEN (SELECT ls.xact_id FROM last_served ls)
                              WHEN EXISTS (SELECT 1 FROM cut) THEN (SELECT ct.xact_id FROM cut ct)
                              ELSE g.h END AS x,
                         CASE WHEN (SELECT count(*) FROM page) > (SELECT b.n FROM bound b)
                              THEN (SELECT ls.seq FROM last_served ls)
                              WHEN EXISTS (SELECT 1 FROM cut) THEN (SELECT ct.seq FROM cut ct)
                              ELSE 0 END AS s
              ) c
              -- Never move back from the position given.
              CROSS JOIN LATERAL (
                  SELECT CASE WHEN p_after_xact IS NOT NULL
                                   AND (p_after_xact, coalesce(p_after_seq, 0)) > (c.x, c.s)
                              THEN p_after_xact ELSE c.x END AS x,
                         CASE WHEN p_after_xact IS NOT NULL
                                   AND (p_after_xact, coalesce(p_after_seq, 0)) > (c.x, c.s)
                              THEN coalesce(p_after_seq, 0) ELSE c.s END AS s
              ) t
        )
    ) END
      FROM gate g
$$;

CREATE OR REPLACE FUNCTION context_cursor(p_profile uuid, p_context uuid)
RETURNS uuid LANGUAGE sql STABLE AS $$
    WITH gate AS (
        SELECT context_readable_by_profile(p_profile, p_context) AS ok
    ),
    vis AS MATERIALIZED (
        -- Through an array, so Postgres expects few rows and looks an edge's ends up by hash. Read
        -- directly, a large set is expected not to fit in memory and is scanned again per event.
        SELECT unnest(ARRAY(SELECT v.resource_id FROM resources_visible_to(p_profile) v)) AS resource_id
    )
    SELECT e.id
          -- The budget: at most _feed_scan_budget() of the context's newest events.
          -- Only the columns the predicates read, in index order, so the walk below streams and
          -- stops at the first event served: the event type is a per-row lookup, not a join that
          -- would hash away the order and filter the whole budget before the LIMIT.
          FROM (SELECT e0.id, e0.event_type_id, e0.category, e0.payload, e0.xact_id,
                       e0.correlation_id, e0.emitter_entity_id, e0.occurred_at,
                       e0.producing_anchor_table, e0.producing_anchor_id
                  FROM kb_events e0
                  CROSS JOIN gate g0
                 WHERE g0.ok
                   AND e0.producing_anchor_table = 'kb_contexts'
                   AND e0.producing_anchor_id = p_context
                 ORDER BY e0.occurred_at DESC, e0.id DESC
                 LIMIT _feed_scan_budget()) e
          CROSS JOIN LATERAL (SELECT t.name FROM kb_event_types t WHERE t.id = e.event_type_id) et
          -- The subject as the payload names it (20261117000000's derivation, unchanged).
          CROSS JOIN LATERAL (
              SELECT CASE
                         WHEN e.payload->'owner' ? 'table' THEN e.payload->'owner'->>'table'
                         WHEN _feed_uuid(e.payload->>'resource_id') IS NOT NULL THEN 'kb_resources'
                         WHEN _feed_uuid(e.payload->>'edge_id') IS NOT NULL THEN 'kb_edges'
                         WHEN _feed_uuid(e.payload->>'block_id') IS NOT NULL THEN 'kb_content_blocks'
                         WHEN _feed_uuid(e.payload->>'blob_id') IS NOT NULL THEN 'kb_blobs'
                         ELSE 'kb_contexts'
                     END AS t,
                     CASE
                         WHEN e.payload->'owner' ? 'table' THEN _feed_uuid(e.payload->'owner'->>'id')
                         WHEN _feed_uuid(e.payload->>'resource_id') IS NOT NULL THEN _feed_uuid(e.payload->>'resource_id')
                         WHEN _feed_uuid(e.payload->>'edge_id') IS NOT NULL THEN _feed_uuid(e.payload->>'edge_id')
                         WHEN _feed_uuid(e.payload->>'block_id') IS NOT NULL THEN _feed_uuid(e.payload->>'block_id')
                         WHEN _feed_uuid(e.payload->>'blob_id') IS NOT NULL THEN _feed_uuid(e.payload->>'blob_id')
                         ELSE p_context
                     END AS id
          ) raw
          -- A block's subject is its resource, and the block rides beside it (item 3).
          CROSS JOIN LATERAL (
              SELECT CASE WHEN raw.t = 'kb_content_blocks' THEN 'kb_resources' ELSE raw.t END AS t,
                     CASE WHEN raw.t = 'kb_content_blocks'
                          THEN (SELECT b.resource_id FROM kb_content_blocks b WHERE b.id = raw.id)
                          ELSE raw.id END AS id,
                     CASE WHEN raw.t = 'kb_content_blocks' THEN raw.id
                          -- block_created nests its block (payloads::BlockCreated).
                          WHEN raw.t = 'kb_resources'
                          THEN coalesce(_feed_uuid(e.payload->>'block_id'),
                                        _feed_uuid(e.payload#>>'{block,block_id}'))
                     END AS block
          ) subj
          -- The kind it is served as, if any (items 1, 5, 6).
          CROSS JOIN LATERAL (SELECT _feed_served_kind(et.name, e.xact_id, e.payload,
                                                  e.producing_anchor_table, e.producing_anchor_id) AS kind) sk
         WHERE e.category = 'domain'
           -- Only a subject the feed knows how to name (item 4).
           AND subj.t IN ('kb_resources', 'kb_edges', 'kb_blobs', 'kb_contexts')
           AND subj.id IS NOT NULL
           AND sk.kind IS NOT NULL
           AND NOT _event_is_admin_act(et.name, e.correlation_id, e.emitter_entity_id, e.xact_id)
           AND (subj.t IS DISTINCT FROM 'kb_edges' OR EXISTS (
                   SELECT 1
                     FROM (
                       -- The edge's row. The home is the context the gate admitted; it bounds
                       -- the lookup to this context's edges.
                       SELECT ed.source_table AS st, ed.source_id AS si,
                              ed.target_table AS tt, ed.target_id AS ti
                         FROM kb_edges ed
                        WHERE ed.id = subj.id
                          AND ed.home_anchor_table = 'kb_contexts'
                          AND ed.home_anchor_id = p_context
                       UNION ALL
                       -- A re-assertion names an id with no row (see item 1): its own source,
                       -- target and home are the existing edge's, so they are tested instead.
                       SELECT e.payload#>>'{source,table}', _feed_uuid(e.payload#>>'{source,id}'),
                              e.payload#>>'{target,table}', _feed_uuid(e.payload#>>'{target,id}')
                        WHERE et.name = 'relationship_asserted'
                          AND e.payload#>>'{home,table}' = 'kb_contexts'
                          AND _feed_uuid(e.payload#>>'{home,id}') = p_context
                          AND NOT EXISTS (SELECT 1 FROM kb_edges ed2 WHERE ed2.id = subj.id)
                     ) ends
                    WHERE CASE ends.st
                              WHEN 'kb_resources' THEN ends.si IN (SELECT resource_id FROM vis)
                              ELSE endpoint_readable_by_profile(p_profile, ends.st, ends.si)
                          END
                      AND CASE ends.tt
                              WHEN 'kb_resources' THEN ends.ti IN (SELECT resource_id FROM vis)
                              ELSE endpoint_readable_by_profile(p_profile, ends.tt, ends.ti)
                          END
                   -- Keeps the lookup a per-event key probe (see Cost above).
                   OFFSET 0))
         ORDER BY e.occurred_at DESC, e.id DESC
         LIMIT 1
$$;

SELECT declare_migration(
    20261230000040,
    'additive',
    'Changes how context_changes_after and context_cursor hold the reader''s visible set, so each edge event looks '
    'its ends up by hash. Same signatures and answers, so a binary written for the earlier bodies reads '
    'the same.'
);
