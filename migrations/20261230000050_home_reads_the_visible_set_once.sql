-- The Atlas home lists the contexts a reader can use, each with how many resources the reader sees in
-- it and when one last changed. Both came from subqueries that read the reader's whole visible set
-- again for every context. It is now read once and grouped by context.
--
-- `graph_home_teams` did the same per team. It now asks about all of the reader's teams at once, through
-- `resources_in_team_scopes`, which holds the rule for what a team's scope reaches. The single-team
-- `resources_in_team_scope` answers through it, so there is one statement of that rule.
--
-- What a later edit must not break: neither read may name `resources_visible_to`, or a function that
-- reads it, inside a subquery that depends on the row being built.
--
-- Additive: one new function, and CREATE OR REPLACE at unchanged signatures returning the same rows.

CREATE OR REPLACE FUNCTION graph_home_contexts(p_profile uuid)
RETURNS TABLE(context_id uuid, name text, slug text, owner_ref text, resource_count integer, last_active_at timestamptz)
LANGUAGE sql STABLE AS $$
    -- One counted set for both numbers, so recency can never reflect a resource the caller can't see
    -- or one that's been soft-deleted.
    WITH seen AS MATERIALIZED (
        SELECT h.anchor_id AS context_id, count(*)::int AS resource_count, max(rr.updated) AS last_active_at
        FROM resources_visible_to(p_profile) v
        JOIN kb_resource_homes h ON h.resource_id = v.resource_id AND h.anchor_table = 'kb_contexts'
        JOIN kb_resources rr ON rr.id = v.resource_id AND rr.is_active
        GROUP BY h.anchor_id
    ),
    -- The first team, by slug, that each context is shared INTO and the profile effectively belongs to.
    shared AS MATERIALIZED (
        SELECT DISTINCT ON (tc.context_id) tc.context_id, tt.slug
        FROM kb_team_contexts tc
        JOIN profile_effective_teams(p_profile) pet ON pet.team_id = tc.team_id
        JOIN kb_teams tt ON tt.id = tc.team_id
        ORDER BY tc.context_id, tt.slug
    )
    SELECT c.id, c.name, c.slug,
           CASE
               WHEN c.owner_table = 'kb_profiles' AND c.owner_id = p_profile THEN '@me'
               WHEN c.owner_table = 'kb_teams' AND owner_team.slug IS NOT NULL THEN '+' || owner_team.slug
               -- Owned by another profile but visible (team-share → that team; otherwise an
               -- explicit read-grant) — label it 'shared', never mis-claim it as '@me'.
               ELSE COALESCE('+' || shared.slug, 'shared')
           END AS owner_ref,
           COALESCE(seen.resource_count, 0) AS resource_count,
           seen.last_active_at
    FROM contexts_readable_by(p_profile) cand
    JOIN kb_contexts c ON c.id = cand.context_id
    LEFT JOIN kb_teams owner_team ON c.owner_table = 'kb_teams' AND owner_team.id = c.owner_id
    LEFT JOIN shared ON shared.context_id = c.id
    LEFT JOIN seen ON seen.context_id = c.id
    ORDER BY owner_ref, c.name;
$$;

CREATE FUNCTION resources_in_team_scopes(p_profile uuid, p_teams uuid[])
RETURNS TABLE(team_id uuid, resource_id uuid)
LANGUAGE sql STABLE AS $$
    -- Each team asked about, with every team whose reach it inherits (itself included).
    WITH scope_teams AS MATERIALIZED (
        SELECT t.id AS team_id, a.team_id AS scope_id
        FROM (SELECT DISTINCT u.id FROM unnest(p_teams) u(id)) t
        CROSS JOIN LATERAL team_ancestors(t.id) a
    ),
    -- What each of those teams reaches, worked out once however many of the teams asked share it.
    reached AS MATERIALIZED (
        -- team-anchored resource read-grant on a scope team
        SELECT g.principal_id AS scope_id, g.subject_id AS resource_id
        FROM kb_access_grants g
        WHERE g.subject_table = 'kb_resources' AND g.principal_table = 'kb_teams' AND g.can_read
          AND g.principal_id IN (SELECT st.scope_id FROM scope_teams st)
        UNION
        SELECT ch.scope_id, h.resource_id
        FROM (
            -- a context SHARED to a scope team
            SELECT tc.team_id AS scope_id, 'kb_contexts' AS home_table, tc.context_id AS home_id
            FROM kb_team_contexts tc
            UNION ALL
            -- a context OWNED by a scope team
            SELECT c.owner_id, 'kb_contexts', c.id
            FROM kb_contexts c WHERE c.owner_table = 'kb_teams'
            UNION ALL
            -- a cogmap JOINED to a scope team
            SELECT tc.team_id, 'kb_cogmaps', tc.cogmap_id
            FROM kb_team_cogmaps tc
            UNION ALL
            -- explicit container-grant: a context or cogmap the scope team holds a read-grant on
            SELECT g.principal_id, g.subject_table, g.subject_id
            FROM kb_access_grants g
            WHERE g.subject_table IN ('kb_cogmaps', 'kb_contexts')
              AND g.principal_table = 'kb_teams' AND g.can_read
        ) ch
        JOIN kb_resource_homes h ON h.anchor_table = ch.home_table AND h.anchor_id = ch.home_id
        WHERE ch.scope_id IN (SELECT st.scope_id FROM scope_teams st)
    )
    SELECT DISTINCT st.team_id, s.resource_id
    FROM scope_teams st
    JOIN reached s ON s.scope_id = st.scope_id
    JOIN resources_visible_to(p_profile) v ON v.resource_id = s.resource_id;
$$;

COMMENT ON FUNCTION resources_in_team_scopes(uuid, uuid[]) IS
'For each team in p_teams, the resources the reader may see that the team reaches, itself or through a
team above it: granted to it, or homed in a context shared to it, owned by it or granted to it, or in a
cognitive map joined or granted to it. A NULL or empty list names no team.';

CREATE OR REPLACE FUNCTION resources_in_team_scope(p_profile uuid, p_team uuid)
RETURNS TABLE(resource_id uuid)
LANGUAGE sql STABLE AS $$
    SELECT s.resource_id FROM resources_in_team_scopes(p_profile, ARRAY[p_team]) s;
$$;

CREATE OR REPLACE FUNCTION graph_home_teams(p_profile uuid)
RETURNS TABLE(team_id uuid, slug text, name text, resource_count int, cogmap_count int)
LANGUAGE sql STABLE AS $$
    WITH member AS MATERIALIZED (
        SELECT t.id, t.slug, t.name
        FROM kb_teams t
        JOIN kb_team_members tm ON tm.team_id = t.id
        WHERE tm.profile_id = p_profile AND t.is_active
    ),
    held AS MATERIALIZED (
        SELECT s.team_id, count(*)::int AS n
        FROM resources_in_team_scopes(p_profile, ARRAY(SELECT m.id FROM member m)) s
        GROUP BY s.team_id
    )
    SELECT m.id, m.slug, m.name,
           COALESCE(held.n, 0),
           (SELECT count(*) FROM kb_team_cogmaps tc WHERE tc.team_id = m.id)::int
    FROM member m
    LEFT JOIN held ON held.team_id = m.id
    ORDER BY m.name;
$$;

SELECT declare_migration(
    20261230000050,
    'additive',
    'Adds resources_in_team_scopes and replaces the bodies of graph_home_contexts, graph_home_teams and resources_in_team_scope. '
    'Signatures, columns and rows are unchanged, so a binary written for the earlier bodies reads the same answers.'
);
