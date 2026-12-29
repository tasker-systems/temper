-- Both search arms rank as they did before 20261229000040 and 20261229000050.
--
-- The exact arm: 20261229000040's body scores the stored vector of every resource that carries any of
-- the words asked for. On real documents that took tens of seconds, against the generated ones it was
-- measured on. This is the body of 20260810000010, which requires every plain word.
--
-- The wide arm: this is the body of 20260808000020. Its replacement was not found slow. It shipped with
-- the exact arm's and goes back with it, so both return on measurements taken together.
--
-- What a later edit must not break: a body that admits more resources is measured on documents of real
-- length, cold as well as warm, before it replaces the one here.
--
-- any_word_tsquery, exact_query_items and exact_query_words stay defined, with no caller, and their
-- comments say so. search_wide gets back the comment of 20261227000010; its body never changed.
--
-- Additive: two CREATE OR REPLACE at byte-identical signatures and return columns, and comments.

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
    SELECT s.rid, s.score
      FROM (
        SELECT r.id AS rid,
               (ts_rank(si.search_vector, websearch_to_tsquery('english', p_query), 33))::real
                   AS score
          FROM kb_resource_search_index si
          JOIN kb_resources_live r                     ON r.id = si.resource_id
          -- The verdict, handed in. NOT `= ANY` — see 20260808000030's header.
          JOIN unnest(p_visible_ids) AS v(resource_id) ON v.resource_id = r.id
         WHERE p_query IS NOT NULL AND p_query <> ''
           AND si.search_vector @@ websearch_to_tsquery('english', p_query)
           -- The bound. NULL is unbounded; '{}' admits nothing.
           AND (p_bound_ids IS NULL OR r.id = ANY(p_bound_ids))
           AND (p_doc_type IS NULL OR EXISTS (
                 SELECT 1 FROM kb_resource_doc_type dt
                  WHERE dt.resource_id = r.id AND dt.doc_type = p_doc_type))
           -- The anchor guard, BOTH kinds (ADJ-1). `anchor_readable_by_profile` dispatches on the
           -- table and fails closed on an unknown or NULL one; `COALESCE(…, false)` so a NULL
           -- reader denies. An unreadable anchor renders as an empty stage, never an error.
           AND (p_anchor_id IS NULL OR (
                 COALESCE(anchor_readable_by_profile(p_anchor_reader, p_anchor_table, p_anchor_id),
                          false)
                 AND EXISTS (
                   SELECT 1 FROM kb_resource_homes h
                    WHERE h.resource_id = r.id
                      AND h.anchor_table = p_anchor_table
                      AND h.anchor_id = p_anchor_id)))
      ) s
     ORDER BY s.score DESC, s.rid
     LIMIT p_limit OFFSET p_offset;
$$;

COMMENT ON FUNCTION __temper_ungated_find_exact(
        uuid[], text, uuid[], varchar, uuid, uuid, text, int, int) IS
$c$THE EXACT FIND BODY, WITH NO VISIBILITY GATE. Do not call this from anywhere that has not already
established an RBAC verdict.

`p_visible_ids` IS that verdict, handed in as a value because a CTE cannot be passed to a function.
The caller is trusted absolutely for it. NULL admits NOTHING (`unnest(NULL)` is zero rows), which is
the fail-closed direction — note this is the OPPOSITE of `p_bound_ids`, where NULL means unbounded
and only '{}' narrows to nothing.

`p_visible_ids` MUST BE DISTINCT. `resources_visible_to` is four UNIONed arms and so is distinct by
construction, but `unnest` of an arbitrary array is not, and a duplicate is not merely redundant: on
the exact arm it duplicates an output row, and on the wide arm it duplicates chunk rows into the
score aggregate, shifting MIN/AVG and inflating count(*) inside `shrunk_best_of_n` — a silently
wrong score rather than an error. The wide arm defends itself with DISTINCT; this is stated as a
precondition because a direct caller can violate it.

`p_anchor_reader` is NOT a visibility gate, and anchor readability is its ONLY use (its charter —
20260810000010). It is read only by `anchor_readable_by_profile`, which dispatches on the anchor
table and covers BOTH kinds (ADJ-1: a context anchor is checked exactly as a cogmap one, because
"may this principal use this anchor as a scope" is one boolean per call and a property of no row, so
it cannot ride in `p_visible_ids`). An unreadable anchor of either kind renders as an empty stage,
never an error. A core given a full `p_visible_ids` will return rows that reader cannot see — that
is the point of the function.

Reached by `/api/search` through `search_exact` -> `query_find_exact`, and by `/api/query` through a
single compiler emitter whose id source is fixed to the hoisted `__temper_vis` CTE. The CI tripwire
`audit-ungated-fragments.sh` derives the call-site set from this prefix. Both are source discipline,
NOT a database permission: the application connects as the owning role, so anyone with a psql
connection can call this directly. Accepted residue, spec §6.$c$;

CREATE OR REPLACE FUNCTION shrunk_best_of_n(
    p_min double precision,
    p_avg double precision,
    p_n   bigint)
RETURNS real
LANGUAGE sql IMMUTABLE AS $$
    SELECT (1.0 - (p_min + (p_avg - p_min) * (1.0 - 1.0 / sqrt(p_n::float8))) / 2.0)::real
$$;

COMMENT ON FUNCTION shrunk_best_of_n(double precision, double precision, bigint) IS
$c$Best-of-N distance shrunk toward the mean by the number of draws that produced it, rescaled from
pgvector's cosine DISTANCE span [0,2] into [0,1].

Takes aggregates rather than computing them: the caller decides what population it is aggregating
over, and that choice is not the same in both of search_wide's branches — the unscoped branch must
re-derive over the resource's full embedded chunk set (aggregating over its own top-k would
condition on the winners and collapse the correction to a no-op), while the scoped branch has no
top-k and aggregates its draw directly.$c$;

COMMENT ON FUNCTION search_wide(uuid, vector, int, varchar, uuid, text, int, int) IS
'The wide arm of /api/search: resources ordered by vec_norm alone, best first. vec_norm rescales the '
'cosine DISTANCE, which spans [0,2], as 1 - d/2, so it lies in [0,1]; wayfind_region_scores.query_cos '
'rescales the same operator as 1 - d. p_k is in CHUNKS and bounds only the index draw of a large '
'unscoped read; p_limit is in RESOURCES and bounds every answer. Ranks only what the principal can '
'see, scoped or not.';

COMMENT ON FUNCTION any_word_tsquery(text) IS
'Unused. Reads the words of a query for an exact arm that returned resources carrying any of them '
'(20261229000040).';

COMMENT ON FUNCTION exact_query_items(text) IS
'Unused. Reads the words of a query for an exact arm that returned resources carrying any of them '
'(20261229000040).';

COMMENT ON FUNCTION exact_query_words(text) IS
'Unused. Reads the words of a query for an exact arm that returned resources carrying any of them '
'(20261229000040).';

SELECT declare_migration(
    20261229000060,
    'additive',
    'Restores the bodies and comments of __temper_ungated_find_exact (20260810000010) and '
    'shrunk_best_of_n (20260808000020) at identical signatures, and the comment of '
    'search_wide: the exact arm requires every plain word and vec_norm takes its earlier length '
    'correction. A binary written for the bodies this replaces '
    'calls both with the same arguments and gets rows of the same shape, usually fewer of them.'
);
