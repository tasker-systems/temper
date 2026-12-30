-- The exact arm parses the question once per search, and gives a resource that holds the question's words
-- in many places its nearness score without comparing every place with every other.
--
-- `ts_rank` builds a nearness score up from each pair of places, towards a top that the length of the
-- resource sets. The pairs of some of the words can only fall short of the pairs of all of them. So when
-- a question has five or more different words and a resource holds them in more than 512 places, the
-- words it holds in most places are scored first, up to 512 places of them. When those alone come to
-- 0.95 of the top, the resource scores the top, which is at most 0.005 above its own score. Every other
-- resource is scored in full. Words here are the ones Postgres makes: `full-text` is three, and `the` none.
--
-- The rest of the body is 20261229000070's.
--
-- What a later edit must keep:
--   * the parse runs once per search (`the_exact_arm_parses_the_question_once`);
--   * a resource scores the top only when some of its words show it to be there, since many places can
--     still be far apart (`words_held_far_apart_are_scored_in_full`);
--   * places are counted, not judged from size: 0.005 holds only for a resource at least that long
--     (`a_short_resource_of_many_words_is_scored_in_full`);
--   * a question with OR or NOT outermost is scored in full, since a score by occurrence does not build up
--     from pairs (`a_question_scored_by_occurrence_is_scored_in_full`).
--
-- Additive: CREATE OR REPLACE at a byte-identical signature and return columns.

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
    -- MATERIALIZED, so each is worked out once however many resources read it.
    WITH question AS MATERIALIZED (
        SELECT websearch_to_tsquery('english', p_query) AS asked
    ), words AS MATERIALIZED (
        -- The question's different words, read from how Postgres prints them: in single quotes, with a
        -- quote inside one doubled.
        --
        -- No row when the resource is scored in full anyway: with OR or NOT outermost, which `ts_rank`
        -- scores by occurrence, or for four different words or fewer. Few words hold few places, 256 each
        -- at most, and in a long resource counting them can cost more than it saves. No lexeme holds a
        -- space, and websearch_to_tsquery puts OR nowhere but outermost.
        SELECT tsvector_to_array(string_agg(l.lexeme[1], ' ')::tsvector) AS asked
          FROM question q, regexp_matches(q.asked::text, '''(?:[^'']|'''')*''', 'g') AS l(lexeme)
         WHERE q.asked::text NOT LIKE '% | %'
           AND (q.asked::text NOT LIKE '!%' OR q.asked::text LIKE '% & %')
        HAVING count(DISTINCT l.lexeme[1]) > 4
    )
    SELECT s.rid, s.score
      FROM (
        SELECT r.id AS rid,
               (CASE WHEN NOT EXISTS (SELECT FROM words)
                     THEN ts_rank(si.search_vector, (SELECT asked FROM question), 33)
                     ELSE (
                    -- A place takes two bytes, so words taking 1,024 or fewer are not worth counting.
                    SELECT CASE WHEN pg_column_size(h.vector) - pg_column_size(h.others) > 1024
                                 AND (SELECT m.places > 512
                                             AND ts_rank(ts_delete(k.held, coalesce(m.beyond, '{}')),
                                                         (SELECT asked FROM question), 0) >= 0.95
                                        -- The question's words the resource holds, and which of them are
                                        -- beyond the first 512 places, those in most places first.
                                        FROM (SELECT ts_delete(h.vector, tsvector_to_array(h.others)) AS held
                                              OFFSET 0) k,
                                             LATERAL (
                                              SELECT sum(p.places) AS places,
                                                     array_agg(p.lexeme) FILTER (WHERE p.upto > 512) AS beyond
                                                FROM (SELECT u.lexeme, n.places,
                                                             sum(n.places) OVER (ORDER BY n.places DESC, u.lexeme) AS upto
                                                        FROM unnest(k.held) u,
                                                             LATERAL (SELECT coalesce(cardinality(u.positions), 0)) n(places)
                                                     ) p) m)
                                THEN (SELECT c.top / (1 + c.top)
                                        FROM (SELECT ts_rank(h.vector, q.asked || q.asked, 1)::float8
                                                     / ts_rank(h.vector, q.asked || q.asked, 0) AS top
                                                FROM question q) c)
                                ELSE ts_rank(h.vector, (SELECT asked FROM question), 33) END
                      -- The vector, and what is left of it without the question's words. OFFSET 0 keeps
                      -- each from being worked out again at each use.
                      FROM (SELECT u.vector, ts_delete(u.vector, w.asked) AS others
                              FROM (SELECT ts_delete(si.search_vector, '{}'::text[]) AS vector OFFSET 0) u,
                                   words w
                            OFFSET 0) h) END)::real AS score
          FROM kb_resource_search_index si
          JOIN kb_resources_live r                     ON r.id = si.resource_id
          -- The verdict, handed in. NOT `= ANY` — see 20260808000030's header.
          JOIN unnest(p_visible_ids) AS v(resource_id) ON v.resource_id = r.id
         WHERE p_query IS NOT NULL AND p_query <> ''
           AND si.search_vector @@ (SELECT asked FROM question)
           -- The bound. NULL is unbounded; '{}' admits nothing.
           AND (p_bound_ids IS NULL OR r.id = ANY(p_bound_ids))
           AND (p_doc_type IS NULL OR EXISTS (
                 SELECT 1 FROM kb_resource_doc_type dt
                  WHERE dt.resource_id = r.id AND dt.doc_type = p_doc_type))
           -- The anchor guard, BOTH kinds (ADJ-1). `anchor_readable_by_profile` dispatches on the
           -- table and fails closed on an unknown or NULL one; `COALESCE(…, false)` so a NULL
           -- reader denies. An unreadable anchor renders as an empty stage, never an error.
           -- The inner SELECT names no column, so it runs once per search. Bare, it runs once per
           -- matching resource.
           AND (p_anchor_id IS NULL OR (
                 (SELECT COALESCE(anchor_readable_by_profile(
                                    p_anchor_reader, p_anchor_table, p_anchor_id), false))
                 AND EXISTS (
                   SELECT 1 FROM kb_resource_homes h
                    WHERE h.resource_id = r.id
                      AND h.anchor_table = p_anchor_table
                      AND h.anchor_id = p_anchor_id)))
      ) s
     ORDER BY s.score DESC, s.rid
     LIMIT p_limit OFFSET p_offset;
$$;

SELECT declare_migration(
    20261230000100,
    'additive',
    'Parses the question of __temper_ungated_find_exact once per search. For a question of five or more '
    'different words, scores a resource holding them in more than 512 places from those it holds most when '
    'they show it to be within 0.005 of the top. Same signature, resources and scale, so a binary written '
    'for the earlier body reads this one unchanged.'
);
