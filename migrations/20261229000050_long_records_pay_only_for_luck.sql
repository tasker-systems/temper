-- vec_norm stops pulling a long resource towards its own average. A resource's best chunk is the best
-- of N tries, so it rises with N by chance. The formula this replaces (20260808000020) corrected for
-- that with the mean distance of all its chunks, which is far for any resource covering several
-- subjects, however well one of its chunks answers the query. This one takes off only what the best of
-- N tries gains by chance.
--
-- What a later edit must not break:
--   1. At N = 1 the correction is exactly 0 and the score is 1 - dist/2.
--   2. The constants belong to the embedding model. The curve in ln(N) is how much nearer the best
--      chunk of an N-chunk resource sits to a query about something else, measured over resources of
--      each size, so chunks of one resource resembling each other are already priced in. 0.03601 is the
--      typical spread of chunk distances for one query times a strength of 0.95. A new model needs both
--      measured again.
--   3. The strength decides how many short resources reach the first page. Lower favours long ones.
--      0.95 keeps their share about where it was.
--   4. p_avg is unused. It stays because dropping it would change the signature.
--
-- Additive: one CREATE OR REPLACE at a byte-identical signature.

CREATE OR REPLACE FUNCTION shrunk_best_of_n(
    p_min double precision,
    p_avg double precision,
    p_n   bigint)
RETURNS real
LANGUAGE sql IMMUTABLE AS $$
    -- greatest(): the correction could otherwise carry a chunk opposite the query below 0.
    SELECT greatest(0.0, 1.0 - (p_min
             + 0.03601 * ln(p_n::float8) * (0.9066 + 0.0320 * ln(p_n::float8))
                       / (1 + 0.2031 * ln(p_n::float8))) / 2.0)::real
$$;

COMMENT ON FUNCTION shrunk_best_of_n(double precision, double precision, bigint) IS
$c$The nearest of a resource's N chunk distances, less what the best of N tries gains by chance,
rescaled from pgvector's cosine DISTANCE span [0,2] into [0,1]. At N = 1 it is 1 - p_min/2.

p_n must count the resource's full embedded chunk set, never a top-k draw: counting only chunks that
won a place in the draw would undo the correction. p_avg is accepted and not used. The constants are
measured for the current embedding model.$c$;

COMMENT ON FUNCTION search_wide(uuid, vector, int, varchar, uuid, text, int, int) IS
'The wide arm of /api/search: resources ordered by vec_norm alone, best first. vec_norm rescales the '
'cosine DISTANCE of the nearest chunk, which spans [0,2], as 1 - d/2 less what the best of many chunks '
'gains by chance (shrunk_best_of_n), so it lies in [0,1]; wayfind_region_scores.query_cos rescales the '
'same operator as 1 - d. p_k is in CHUNKS and bounds only the index draw of a large unscoped read; '
'p_limit is in RESOURCES and bounds every answer. Ranks only what the principal can see, scoped or not.';

SELECT declare_migration(
    20261229000050,
    'additive',
    'Replaces the body of shrunk_best_of_n at an identical signature. Similarity search ranks by a new '
    'length correction. An older binary reads vec_norm on the same [0,1] scale, in a different order.'
);
