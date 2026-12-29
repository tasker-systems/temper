-- The exact arm matches a resource that carries ANY of the words asked for, and a word counts for
-- more the fewer of the caller's resources carry it. The body it replaces (20260810000010) needed
-- every word, so one word a resource did not use hid it.
--
-- Quoted phrases, a leading minus and OR still decide what may match. A quoted phrase is required;
-- plain words beside it then only rank.
--
-- What a later edit must not break:
--   1. Rarity is counted over `allowed` and nothing wider. A count that reached past the caller's own
--      resources would let a score disclose how common a word is in content they cannot see.
--   2. So fts_norm is no longer a property of the document alone: the same resource scores
--      differently for another caller or another scope. Compare it only within one answer.
--   3. Rarity is taken before LIMIT, so every page of one search uses the same weights.
--   4. A resource the old body returned is still returned: any-word matching is a superset.
--
-- Additive: one new helper, and one CREATE OR REPLACE at a byte-identical signature and return
-- columns.

CREATE FUNCTION any_word_tsquery(p_query text)
RETURNS tsquery
LANGUAGE sql STABLE AS $$
  -- websearch_to_tsquery never nests: it is OR over branches, each an AND of items, and an item is a
  -- word, a phrase, or either of those negated. Splitting its text on those two operators is exact.
  -- A doubled minus negates twice, as in a pasted `--flag`, so the pair is dropped and it is a word.
  WITH branch AS (
    SELECT b.t, b.n
      FROM regexp_split_to_table(
             regexp_replace(websearch_to_tsquery('english', p_query)::text, '(!!)+(?=[!''(])', '', 'g'),
             ' \| ')
           WITH ORDINALITY AS b(t, n)
  ),
  item AS (
    SELECT b.n, i.i,
           i.i LIKE '!%' AS negated,
           -- A phrase the caller quoted, as opposed to one the parser made of a hyphenated word.
           i.i IN (SELECT phraseto_tsquery('english', m.m[1])::text
                     FROM regexp_matches(p_query, '"([^"]*)"', 'g') AS m(m)) AS quoted
      FROM branch b, regexp_split_to_table(b.t, ' & ') AS i(i)
     WHERE i.i <> ''
  ),
  part AS (
    SELECT n,
           string_agg(i, ' & ') FILTER (WHERE negated) AS negations,
           string_agg(i, ' & ') FILTER (WHERE quoted)  AS phrases,
           string_agg(regexp_replace(i, ' <[-0-9]+> ', ' | ', 'g'), ' | ')
             FILTER (WHERE NOT negated AND NOT quoted)  AS words
      FROM item
     GROUP BY n
  )
  SELECT string_agg('(' || concat_ws(' & ', COALESCE(phrases, '(' || words || ')'), negations) || ')',
                    ' | ')::tsquery
    FROM part
$$;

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
  WITH q AS MATERIALIZED (
    SELECT any_word_tsquery(p_query) AS admits, websearch_to_tsquery('english', p_query) AS asked
     WHERE p_query <> ''
  ),
  -- Every distinct word asked for that is not under a minus.
  term AS MATERIALIZED (
    SELECT DISTINCT m.m[1] AS lexeme, m.m[1]::tsquery AS tq
      FROM q,
           regexp_matches(
             regexp_replace(
               regexp_replace(q.asked::text, '(!!)+(?=[!''(])', '', 'g'),
               '!\( .*? \)|!''(?:[^'']|'''')*''', '', 'g'),
             '(''(?:[^'']|'''')*'')', 'g') AS m(m)
  ),
  allowed AS MATERIALIZED (
    SELECT r.id
      FROM kb_resources_live r
      -- The verdict, handed in. NOT `= ANY` — see 20260808000030's header.
      JOIN unnest(p_visible_ids) AS v(resource_id) ON v.resource_id = r.id
     -- The bound. NULL is unbounded; '{}' admits nothing.
     WHERE (p_bound_ids IS NULL OR r.id = ANY(p_bound_ids))
       AND (p_doc_type IS NULL OR EXISTS (
             SELECT 1 FROM kb_resource_doc_type dt
              WHERE dt.resource_id = r.id AND dt.doc_type = p_doc_type))
       -- The anchor guard, both kinds, failing closed (20260810000010).
       AND (p_anchor_id IS NULL OR (
             COALESCE(anchor_readable_by_profile(p_anchor_reader, p_anchor_table, p_anchor_id),
                      false)
             AND EXISTS (
               SELECT 1 FROM kb_resource_homes h
                WHERE h.resource_id = r.id
                  AND h.anchor_table = p_anchor_table
                  AND h.anchor_id = p_anchor_id)))
  ),
  doc AS (
    -- ts_filter keeps all four weights: it is here to unpack each stored vector once instead of once
    -- per word, and OFFSET 0 keeps the planner from undoing that.
    SELECT si.resource_id AS rid, ts_filter(si.search_vector, '{a,b,c,d}') AS sv
      FROM q, kb_resource_search_index si
      JOIN allowed a ON a.id = si.resource_id
     WHERE si.search_vector @@ q.admits
    OFFSET 0
  ),
  hit AS MATERIALIZED (
    -- One row per resource and word it carries. A resource admitted by a minus alone carries none and
    -- keeps one empty row.
    SELECT d.rid, t.lexeme, t.rank
      FROM doc d
      LEFT JOIN LATERAL (
        SELECT x.lexeme, x.rank
          FROM (SELECT lexeme, ts_rank(d.sv, tq, 1) AS rank FROM term OFFSET 0) x
         WHERE x.rank > 0) t ON true
  ),
  weight AS (
    SELECT lexeme,
           ln(1 + ((SELECT count(*) FROM allowed) - count(*) + 0.5) / (count(*) + 0.5)) AS w
      FROM hit
     WHERE lexeme IS NOT NULL
     GROUP BY lexeme
  ),
  scored AS (
    SELECT h.rid, COALESCE(sum(w.w * h.rank), 0) AS s
      FROM hit h
      LEFT JOIN weight w USING (lexeme)
     GROUP BY h.rid
  )
  SELECT s.rid, (s.s / (s.s + 1))::real
    FROM scored s
   ORDER BY s.s DESC, s.rid
   LIMIT p_limit OFFSET p_offset;
$$;

COMMENT ON FUNCTION any_word_tsquery(text) IS
'What a resource must match for the exact arm to return it: any of the plain words, every quoted '
'phrase, and nothing under a leading minus, within each side of an OR. The words of a query that also '
'quotes a phrase are left out, because they rank and do not admit. NULL or no indexable word gives '
'NULL, which matches nothing.';

COMMENT ON FUNCTION __temper_ungated_find_exact(
    uuid[], text, uuid[], varchar, uuid, uuid, text, int, int) IS
$c$THE EXACT FIND BODY, WITH NO VISIBILITY GATE. Do not call this from anywhere that has not already
established an RBAC verdict.

Returns resources that match `any_word_tsquery(p_query)`. The score adds up each word's ts_rank,
divided by the log of the document's length and weighted by how few eligible resources carry the word,
then becomes s/(s+1), in [0,1). Eligible means visible, live, and inside the bound, anchor and doc type
of this call, so a score is comparable only within one answer.

`p_visible_ids` IS the verdict, handed in as a value because a CTE cannot be passed to a function. The
caller is trusted absolutely for it. NULL admits NOTHING, the OPPOSITE of `p_bound_ids`, where NULL
means unbounded and only '{}' narrows to nothing.

`p_visible_ids` MUST BE DISTINCT. `resources_visible_to` is distinct by construction, but `unnest` of
an arbitrary array is not, and a duplicate here counts a resource's words twice.

`p_anchor_reader` is NOT a visibility gate, and anchor readability is its ONLY use (20260810000010).
It is read only by `anchor_readable_by_profile`, which covers both kinds of anchor. An unreadable
anchor renders as an empty stage, never an error. A core given a full `p_visible_ids` will return rows
that reader cannot see — that is the point of the function.

Reached by `/api/search` through `query_find_exact`, and by `/api/query` through a single compiler
emitter whose id source is fixed to the hoisted `__temper_vis` CTE. The CI tripwire
`audit-ungated-fragments.sh` derives the call-site set from this prefix. Both are source discipline,
NOT a database permission: the application connects as the owning role, so anyone with a psql connection
can call this directly.$c$;

SELECT declare_migration(
    20261229000010,
    'additive',
    'Adds any_word_tsquery and replaces the body of __temper_ungated_find_exact at an identical '
    'signature and return columns: the exact arm matches any word asked for and weights each by how few '
    'of the caller''s eligible resources carry it. An older binary calls the same function with the '
    'same arguments and gets rows of the same shape, in a different order and usually more of them.'
);
