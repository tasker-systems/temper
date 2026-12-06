-- A context-scoped selection decides the anchor's readability once per statement, not once per
-- visible row. The 14-argument selection core (20261104000000) is CREATE OR REPLACEd with its body
-- unchanged but for one conjunct: the anchor check is an uncorrelated scalar subquery, which the
-- planner runs once as an InitPlan.
--
-- Why it ran per row: a SQL function's statement is planned with its arguments as parameters. Under
-- a generic plan (PostgreSQL 17 plans every SQL-function statement generically; 18 can choose
-- either) `p_anchor_id IS NULL OR (…)` cannot fold, so the call sat inside a per-row qual and
-- context_readable_by_profile ran once for every resource the caller can see. The subquery makes
-- the call an InitPlan however the statement is planned.
--
-- What a later edit must not break:
--   1. THE ANCHOR CHECK STAYS A SCALAR SUBQUERY over parameters alone. Inlining it back into the
--      conjunct, or correlating it with a row, restores one call per visible row.
--   2. It is still the authorization predicate: anchor_readable_by_profile, COALESCEd to false, AND
--      the home match. An unreadable anchor, or a NULL reader, admits nothing.
--   3. Everything 20260815000040 and 20261104000000 list: no DEFAULT, p_properties last, the
--      relation the property predicate reads, the fail-closed guards, one counted set per ask.
--   4. Every overload delegates here (13-, 16-argument cores; the list cores), so none is replaced.
--
-- Additive: one CREATE OR REPLACE at a byte-identical signature and return columns. No DROP.

CREATE OR REPLACE FUNCTION __temper_ungated_find_resources_with(
    p_visible_ids    uuid[],
    p_doc_types      text[],
    p_tags           text[],
    p_facets         jsonb,
    p_stage          text,
    p_status         text,
    p_owner_profile  uuid,
    p_owner_handle   text,
    p_title_contains text,
    p_artifact_asks  jsonb,
    p_anchor_table   varchar,
    p_anchor_id      uuid,
    p_anchor_reader  uuid,
    p_properties     jsonb)
RETURNS TABLE (resource_id uuid)
LANGUAGE sql STABLE AS $$
    SELECT r.id
      FROM kb_resources r
      JOIN kb_resources_live lv                    ON lv.id = r.id
      JOIN unnest(p_visible_ids) AS v(resource_id) ON v.resource_id = r.id
      JOIN kb_resource_homes h                     ON h.resource_id = r.id
     WHERE (p_doc_types IS NULL OR EXISTS (
             SELECT 1 FROM kb_resource_doc_type dt
              WHERE dt.resource_id = r.id AND dt.doc_type = ANY(p_doc_types)))
       AND (p_stage IS NULL OR EXISTS (
             SELECT 1 FROM kb_resource_workflow_props wp
              WHERE wp.resource_id = r.id AND wp.stage = p_stage))
       AND (p_status IS NULL OR EXISTS (
             SELECT 1 FROM kb_resource_workflow_props wp
              WHERE wp.resource_id = r.id AND wp.status = p_status))
       AND (p_owner_profile IS NULL OR h.owner_profile_id = p_owner_profile)
       AND (p_owner_handle IS NULL OR EXISTS (
             SELECT 1 FROM kb_profiles p
              WHERE p.id = h.owner_profile_id AND p.handle = p_owner_handle))
       AND (p_title_contains IS NULL OR r.title ILIKE '%' || p_title_contains || '%')
       AND (p_tags IS NULL OR (
             SELECT coalesce(array_agg(DISTINCT lower(pe.element #>> '{}')), '{}')
               FROM kb_property_elements pe
              WHERE pe.owner_table = 'kb_resources' AND pe.owner_id = r.id
                AND pe.property_key = 'tags'
           ) @> ARRAY(SELECT lower(x) FROM unnest(p_tags) AS x))
       AND (p_facets IS NULL OR (
             jsonb_typeof(p_facets) = 'array'
             AND NOT EXISTS (
               SELECT 1 FROM jsonb_array_elements(
                 CASE jsonb_typeof(p_facets) WHEN 'array' THEN p_facets ELSE '[]'::jsonb END) AS f
                WHERE NOT EXISTS (
                  SELECT 1 FROM kb_property_elements pe
                   WHERE pe.owner_table = 'kb_resources' AND pe.owner_id = r.id
                     AND pe.property_key = 'facet'
                     AND f->>'key' IS NOT NULL
                     AND pe.element @> jsonb_build_object(f->>'key', f->>'value')))))
       AND (p_properties IS NULL OR (
             jsonb_typeof(p_properties) = 'array'
             AND NOT EXISTS (
               SELECT 1 FROM _temper_property_predicates_parse(p_properties) AS q
                WHERE NOT EXISTS (
                  SELECT 1 FROM kb_resource_properties rp
                   WHERE rp.resource_id = r.id
                     AND rp.property_key = q.property_key
                     AND _temper_property_op_match(q.op, q.vals, q.direction, q.bound, rp.property_value)))))
       -- Fail-closed as p_properties is: NULL narrows nothing, `[]` is the vacuous conjunction, and
       -- anything but an array narrows to zero. An element that is not an ask names no shape, so
       -- its population is empty and no resource satisfies the list.
       AND (p_artifact_asks IS NULL OR (
             jsonb_typeof(p_artifact_asks) = 'array'
             AND (jsonb_array_length(CASE jsonb_typeof(p_artifact_asks)
                                       WHEN 'array' THEN p_artifact_asks ELSE '[]'::jsonb END) = 0
                  OR r.id IN (
                    SELECT m.resource_id
                      FROM jsonb_array_elements(
                             CASE jsonb_typeof(p_artifact_asks)
                               WHEN 'array' THEN p_artifact_asks ELSE '[]'::jsonb END)
                             WITH ORDINALITY AS k(ask, n)
                     CROSS JOIN LATERAL __temper_ungated_artifact_ask_population(
                             p_visible_ids, p_anchor_reader, k.ask) AS m
                     WHERE m.matched
                     GROUP BY m.resource_id
                    HAVING count(DISTINCT k.n) = jsonb_array_length(
                             CASE jsonb_typeof(p_artifact_asks)
                               WHEN 'array' THEN p_artifact_asks ELSE '[]'::jsonb END)))))
       AND (p_anchor_id IS NULL OR (
             (SELECT COALESCE(anchor_readable_by_profile(p_anchor_reader, p_anchor_table,
                                                         p_anchor_id),
                              false))
             AND h.anchor_table = p_anchor_table
             AND h.anchor_id = p_anchor_id));
$$;

COMMENT ON FUNCTION __temper_ungated_find_resources_with(
        uuid[], text[], text[], jsonb, text, text, uuid, text, text, jsonb, varchar, uuid, uuid,
        jsonb) IS
    'The selection core, widened with p_artifact_asks: a jsonb array of asks (ValidatedAsk::bind), AND-ed, each satisfied by a resource owning an artifact its counted set (__temper_ungated_artifact_ask_population) marks matched; the predicates within an ask hold of one artifact. NULL narrows nothing, [] is the vacuous conjunction, anything but an array narrows to zero. p_anchor_reader reads the shape''s home as it reads the stage anchor. The stage anchor''s readability is an uncorrelated scalar subquery, evaluated once per statement rather than per visible row (20261206000020). No DEFAULT on any parameter, and p_artifact_asks beside neither jsonb narrowing, for the reasons recorded on 20260815000040 (20261104000000).';

SELECT declare_migration(
    20261206000020,
    'additive',
    'CREATE OR REPLACE of the 14-argument __temper_ungated_find_resources_with at a byte-identical signature and return columns: the stage anchor check (anchor_readable_by_profile, COALESCEd to false) moves into an uncorrelated scalar subquery so it is evaluated once per statement. Same rows for every argument; no other function, table or default changes; no DROP.'
);
