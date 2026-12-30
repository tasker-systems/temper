-- The audit sweep lists the findings a principal should audit next. It counts only citations of a source
-- the principal can read, and asked that of each finding in turn, as `source IN (member) OR source IN
-- (delta)`. Postgres hashes such a test only while it expects the set to fit in memory. Past that size it
-- read the principal's whole readable set again for every citation.
--
-- `audit_drift_sweep` and `resource_stale_citations_multi` now gather every citation first, put the two
-- sets in one, `readable`, and join them once.
--
-- The answers are unchanged. A finding is still judged on `member` alone and a cited source on `member`
-- or `delta` (20261120000020). A finding with no readable source has no row in `scored`, where it had a
-- row with a magnitude of 0; both readers of `scored` already asked for a magnitude above 0.
--
-- What a later edit must not break:
--   * `cited` stays MATERIALIZED and `readable` is tested outside it. Tested where the citations are
--     found, Postgres reads the set again for each finding.
--   * The finding gate must not read `readable`, or the queue offers what the audit gate refuses.
--
-- Additive: CREATE OR REPLACE at byte-identical signatures and return columns, returning the same rows.

CREATE OR REPLACE FUNCTION resource_stale_citations_multi(p_findings uuid[], p_principal uuid)
RETURNS TABLE(finding_id uuid, block_id uuid, source_id uuid) LANGUAGE sql STABLE AS $$
    WITH member AS MATERIALIZED (
        SELECT resource_id FROM resources_visible_by_membership(p_principal)
    ),
    readable AS MATERIALIZED (
        SELECT resource_id FROM member
        UNION ALL
        SELECT resource_id FROM resources_public_within(p_principal)
    ),
    gated AS (
        SELECT f.fid
          FROM unnest(p_findings) AS f(fid)
         WHERE f.fid IN (SELECT resource_id FROM member)
    ),
    cited AS MATERIALIZED (
        SELECT g.fid, l.block_id, l.source_id
          FROM gated g
          CROSS JOIN LATERAL resource_live_citations(g.fid) l
    ),
    -- THE SOURCE GATE, applied to the citations before any arm below reads them: a citation is
    -- stale for a principal only when it can read the cited source.
    readable_cited AS MATERIALIZED (
        SELECT c.fid, c.block_id, c.source_id
          FROM cited c
         WHERE c.source_id IN (SELECT resource_id FROM readable)
    )
    SELECT lc.fid, lc.block_id, lc.source_id
      FROM readable_cited lc
      JOIN kb_content_blocks b  ON b.id  = lc.block_id
      JOIN kb_events         be ON be.id = b.last_event_id
      -- `ab.resource_id = lc.fid` keeps each finding's watermark its own; see `20260828000020`.
      CROSS JOIN LATERAL (
          SELECT
              max(a.created)                                         AS finding_wm,
              max(a.created) FILTER (WHERE a.block_id = lc.block_id) AS block_wm
            FROM kb_citation_audits a
            JOIN kb_content_blocks ab
              ON ab.id = a.block_id AND ab.resource_id = lc.fid
           WHERE a.source_kind = 'resource'
             AND a.source_id   = lc.source_id
             AND a.audited_by_profile_id = p_principal
      ) w
     WHERE w.finding_wm IS NOT NULL
       AND ( w.block_wm IS NULL
          OR be.occurred_at > w.block_wm
          OR EXISTS (SELECT 1 FROM kb_content_blocks sb
                       JOIN kb_events se ON se.id = sb.last_event_id
                      WHERE sb.resource_id = lc.source_id
                        AND se.occurred_at > w.block_wm) );
$$;

CREATE OR REPLACE FUNCTION audit_drift_sweep(p_principal uuid, p_limit integer)
RETURNS TABLE(cogmap_id uuid, finding_id uuid, uncovered integer) LANGUAGE sql STABLE AS $$
    WITH member AS MATERIALIZED (
        SELECT resource_id FROM resources_visible_by_membership(p_principal)
    ),
    readable AS MATERIALIZED (
        SELECT resource_id FROM member
        UNION ALL
        SELECT resource_id FROM resources_public_within(p_principal)
    ),
    candidates AS (
        SELECT h.anchor_id AS cogmap_id, r.id AS finding_id
          FROM steward_candidate_cogmaps(p_principal) m
          JOIN kb_resource_homes h
            ON h.anchor_table = 'kb_cogmaps' AND h.anchor_id = m.cogmap_id
          JOIN kb_resources r ON r.id = h.resource_id
         WHERE r.is_active
           AND r.ingest_state = 'complete'
           -- The audit gate's own predicate, so the queue cannot offer what the gate refuses.
           AND r.id IN (SELECT resource_id FROM member)
    ),
    cited AS MATERIALIZED (
        SELECT c.cogmap_id, c.finding_id, l.block_id, l.source_id
          FROM candidates c
          CROSS JOIN LATERAL resource_live_citations(c.finding_id) l
    ),
    -- MATERIALIZED IS LOAD-BEARING, NOT STYLE (`20260727000010`). `magnitude` and `coverage` here
    -- are READABLE: distinct sources this principal can read, and those of them anyone has audited at
    -- this citation. One pass over the citations yields both.
    scored AS MATERIALIZED (
        SELECT lc.cogmap_id, lc.finding_id,
               count(DISTINCT lc.source_id)::int AS magnitude,
               count(DISTINCT lc.source_id) FILTER (WHERE EXISTS (
                   SELECT 1 FROM kb_citation_audits a
                    WHERE a.block_id    = lc.block_id
                      AND a.source_kind = 'resource'
                      AND a.source_id   = lc.source_id))::int AS coverage
          FROM cited lc
         WHERE lc.source_id IN (SELECT resource_id FROM readable)
         GROUP BY lc.cogmap_id, lc.finding_id
    ),
    -- THE SHORT-CIRCUIT, set-wise (`20260828000020`): only findings the uncovered arm did not admit.
    stale AS (
        SELECT DISTINCT m.finding_id
          FROM resource_stale_citations_multi(
                   ARRAY(SELECT s.finding_id FROM scored s
                          WHERE s.magnitude > 0 AND s.coverage >= s.magnitude),
                   p_principal) m
    ),
    -- THE ORDERING KEY is unchanged from `20260726000010`; read its rationale there.
    ranked AS (
        SELECT s.cogmap_id, s.finding_id, s.magnitude, s.coverage,
               (s.coverage < s.magnitude) AS is_uncovered,
               row_number() OVER (PARTITION BY (s.coverage < s.magnitude)
                                  ORDER BY (s.magnitude - s.coverage) DESC, s.finding_id) AS rn
          FROM scored s
         WHERE s.magnitude > 0
           AND ( s.coverage < s.magnitude
              OR s.finding_id IN (SELECT finding_id FROM stale) )
    )
    SELECT k.cogmap_id, k.finding_id, (k.magnitude - k.coverage) AS uncovered
      FROM ranked k
     ORDER BY k.rn, k.is_uncovered DESC, (k.magnitude - k.coverage) DESC, k.finding_id
     LIMIT p_limit;
$$;

SELECT declare_migration(
    20261230000080,
    'additive',
    'Replaces the bodies of audit_drift_sweep and resource_stale_citations_multi at unchanged signatures. Columns and rows are '
    'unchanged, so a binary written for the earlier bodies reads the same answers.'
);
