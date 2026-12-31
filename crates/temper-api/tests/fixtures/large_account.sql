-- One large account, for `large_account_reads_test.rs`.
--
-- Every id is `md5(<kind><n>)::uuid`, so the test names a row without looking it up:
--   p profile · t team · c context · m cognitive map · r resource · e edge · g region
--   v event · w the event behind an edge · b block · k chunk · l blob · a data artifact
--   z artifact shape · i invocation · u admin-ledger event
-- Edges are in four sets: e the bulk of them · o tasks advancing r10 · d a line of derivations from r1
-- · f resources derived from blobs.
--
-- The reader is p1. Its own account is 22,000 resources and every edge among them, through its own
-- resources, 14 teams, 14 maps and 40 contexts. About as many again reach it by sharing: contexts
-- shared to its teams and to the teams above them, contexts opened to people under a team, and read
-- grants on single resources, contexts and maps. It sees 45,000 of the 50,000 in all, and 320 contexts.
-- The sizes are what the check depends on:
--   * 50,000 homed resources in 460 contexts. The planner then expects a reader's visible set to fit in
--     what Postgres will hash at the default `work_mem`. The test asks every read again after telling the
--     planner that the contexts are fewer, so that it expects a set past that size.
--   * r1 has 200 connections, so a read that recomputes per connection pays for all of them.
--   * m2 and c1 home thousands of edges, for the reads that check each edge's ends.
--   * p2 wrote 200,000 share and grant records, nine in ten naming a context that is someone's personal
--     space, so an admin's read of p2's acts that asks whose space it is for every record pays for all.
--     The count is what makes that read outlast CI's limit as well as the default one.
--   * 320 readable contexts, so a read that works out the visible set once per context pays for it.
--
-- Triggers and foreign keys are off (`session_replication_role = replica`): the rows are written in
-- bulk rather than through the event projections. The caller runs this on ONE connection and
-- vacuums afterwards.

SET session_replication_role = replica;
SET synchronous_commit = off;
SELECT setseed(0.42);

CREATE FUNCTION pg_temp.id(k text, n bigint) RETURNS uuid LANGUAGE sql IMMUTABLE AS
$$ SELECT md5(k || n)::uuid $$;
-- A made-up word no stemmer changes.
CREATE FUNCTION pg_temp.wd(n int) RETURNS text LANGUAGE sql IMMUTABLE AS
$$ SELECT 'q' || translate(n::text, '0123456789', 'bcdfghjklm') || 'x' $$;
CREATE FUNCTION pg_temp.ev(k text) RETURNS uuid LANGUAGE sql STABLE AS
$$ SELECT id FROM kb_event_types WHERE name = k $$;

INSERT INTO kb_profiles (id, handle, display_name, email)
SELECT pg_temp.id('p', n), 'user' || n, 'user' || n, 'user' || n || '@test.com'
  FROM generate_series(1, 60) n;
INSERT INTO kb_principal_standing (profile_id, state)
SELECT pg_temp.id('p', n), 'approved' FROM generate_series(1, 60) n;
INSERT INTO kb_principal_governance (profile_id) VALUES (pg_temp.id('p', 1));
INSERT INTO kb_profile_auth_links (id, profile_id, auth_provider, auth_provider_user_id, email, is_default)
VALUES (pg_temp.id('auth', 1), pg_temp.id('p', 1), 'test-provider', 'test|large-account', 'user1@test.com', true);
INSERT INTO kb_entities (id, profile_id, name)
SELECT pg_temp.id('n', n), pg_temp.id('p', n), 'user' || n || '@web' FROM generate_series(1, 60) n;

INSERT INTO kb_teams (id, slug, name)
SELECT pg_temp.id('t', n), 'team' || n, 'team' || n FROM generate_series(1, 40) n;
INSERT INTO kb_team_members (team_id, profile_id, role)
SELECT pg_temp.id('t', n), pg_temp.id('p', 1), 'owner' FROM generate_series(1, 14) n;
INSERT INTO kb_team_members (team_id, profile_id, role)
SELECT DISTINCT pg_temp.id('t', 1 + (p * k * 7) % 40), pg_temp.id('p', p), 'member'::team_role
  FROM generate_series(2, 60) p, generate_series(1, 3) k;

-- Teams 1..14 sit under 31..34, and those under 35. The reader reaches all of them.
INSERT INTO kb_teams_parents (child_id, parent_id)
SELECT pg_temp.id('t', n), pg_temp.id('t', 31 + n % 4) FROM generate_series(1, 14) n
UNION ALL
SELECT pg_temp.id('t', n), pg_temp.id('t', 35) FROM generate_series(31, 34) n
UNION ALL
SELECT pg_temp.id('t', 36), pg_temp.id('t', 35);

-- Contexts 1..40 are the reader's (half through a team); 41..460 belong to other people, but for the
-- ten that team 36 owns and opens to everyone under team 35.
INSERT INTO kb_contexts (id, owner_table, owner_id, slug, name, shape_materialized_event_id)
SELECT pg_temp.id('c', n),
       CASE WHEN (n <= 40 AND n % 2 = 0) OR n BETWEEN 311 AND 320 THEN 'kb_teams' ELSE 'kb_profiles' END,
       CASE WHEN n <= 40 AND n % 2 = 0 THEN pg_temp.id('t', 1 + n % 14)
            WHEN n BETWEEN 311 AND 320 THEN pg_temp.id('t', 36)
            WHEN n <= 40 THEN pg_temp.id('p', 1)
            ELSE pg_temp.id('p', 2 + n % 58) END,
       'ctx' || n, 'ctx' || n, CASE WHEN n <= 2 THEN pg_temp.id('v', 1) END
  FROM generate_series(1, 460) n;
INSERT INTO kb_cogmaps (id, name, telos_resource_id, shape_materialized_event_id)
SELECT pg_temp.id('m', n), 'map' || n, pg_temp.id('r', 15000 + n), pg_temp.id('v', 1)
  FROM generate_series(1, 20) n;
INSERT INTO kb_team_cogmaps (cogmap_id, team_id)
SELECT pg_temp.id('m', n), pg_temp.id('t', n) FROM generate_series(1, 20) n;

-- Sharing. Contexts 1..70 are shared to the reader's teams and 71..300 to the teams above them,
-- 301..310 are granted to the reader or to a team, and team 36 opens its own. Maps 15..17 are granted.
INSERT INTO kb_team_contexts (context_id, team_id)
SELECT pg_temp.id('c', n), pg_temp.id('t', CASE WHEN n <= 70 THEN 1 + n % 14 ELSE 31 + n % 5 END)
  FROM generate_series(1, 300) n;
INSERT INTO kb_team_public_within (team_id, anchor_id) VALUES (pg_temp.id('t', 36), pg_temp.id('t', 35));
INSERT INTO kb_access_grants (subject_table, subject_id, principal_table, principal_id, can_read, granted_by_profile_id)
SELECT g.kind, pg_temp.id(g.k, n), CASE WHEN n % 2 = 0 THEN 'kb_teams' ELSE 'kb_profiles' END,
       CASE WHEN n % 2 = 0 THEN pg_temp.id('t', 1 + n % 14) ELSE pg_temp.id('p', 1) END, true, pg_temp.id('p', 2)
  FROM (VALUES ('kb_resources', 'r', 22001, 36000), ('kb_contexts', 'c', 301, 310), ('kb_cogmaps', 'm', 15, 17))
       g(kind, k, first, last), generate_series(g.first, g.last) n;

INSERT INTO kb_resources (id, title, origin_uri, created, updated)
SELECT pg_temp.id('r', n), 'Title ' || pg_temp.wd(1 + n % 900) || ' ' || n, 'u://' || n,
       now() - random() * interval '400 days', now() - random() * interval '200 days'
  FROM generate_series(1, 50000) n;
-- 1..10000 in c1, ..14000 in c2, ..17000 in the reader's maps (m2 has most), ..22000 over c3..c40;
-- 22001 on are in other people's contexts.
INSERT INTO kb_resource_homes (id, resource_id, anchor_table, anchor_id, originator_profile_id, owner_profile_id)
SELECT pg_temp.id('h', n), pg_temp.id('r', n),
       CASE WHEN n BETWEEN 14001 AND 17000 THEN 'kb_cogmaps' ELSE 'kb_contexts' END,
       CASE WHEN n <= 10000 THEN pg_temp.id('c', 1)
            WHEN n <= 14000 THEN pg_temp.id('c', 2)
            WHEN n <= 15000 THEN pg_temp.id('m', 2)
            WHEN n <= 17000 THEN pg_temp.id('m', 1 + n % 14)
            WHEN n <= 22000 THEN pg_temp.id('c', 3 + n % 38)
            ELSE pg_temp.id('c', 41 + n % 420) END,
       pg_temp.id('p', 1),
       CASE WHEN n <= 10000 OR (n BETWEEN 17001 AND 22000 AND n % 2 = 0) THEN pg_temp.id('p', 1)
            ELSE pg_temp.id('p', 2 + n % 58) END
  FROM generate_series(1, 50000) n;

INSERT INTO kb_properties (id, owner_table, owner_id, property_key, property_value, asserted_by_event_id, last_event_id)
SELECT gen_random_uuid(), 'kb_resources', pg_temp.id('r', n), k,
       CASE k WHEN 'doc_type' THEN to_jsonb((ARRAY['task','research','session','concept','goal','decision'])[1 + n % 6])
              WHEN 'temper-stage' THEN to_jsonb((ARRAY['backlog','in-progress','done'])[1 + n % 3])
              WHEN 'temper-mode' THEN '"build"' WHEN 'temper-effort' THEN '"small"'
              WHEN 'temper-status' THEN '"active"'
              ELSE to_jsonb(ARRAY['tag' || n % 50, 'tag' || n % 7]) END,
       pg_temp.id('v', n), pg_temp.id('v', n)
  FROM generate_series(1, 50000) n,
       unnest(ARRAY['doc_type','tags','temper-stage','temper-mode','temper-effort','temper-status']) k
 WHERE k IN ('doc_type', 'tags') OR n % 6 IN (0, 4);

-- One event per resource and one per edge: the change feeds, the drift sweeps and the staleness
-- reads all walk these.
-- The edges' come first in commit order, so a feed read from the start meets edges at once.
INSERT INTO kb_events (id, event_type_id, emitter_entity_id, producing_anchor_table, producing_anchor_id, payload, occurred_at, created)
SELECT pg_temp.id('w', n), pg_temp.ev('relationship_asserted'), pg_temp.id('n', 1),
       h.anchor_table, h.anchor_id, jsonb_build_object('edge_id', pg_temp.id('e', n * 2 - 1)),
       now() - n * interval '1 minute', now() - n * interval '1 minute'
  FROM generate_series(1, 22000) n JOIN kb_resource_homes h ON h.resource_id = pg_temp.id('r', n);
INSERT INTO kb_events (id, event_type_id, emitter_entity_id, producing_anchor_table, producing_anchor_id, payload, occurred_at, created)
SELECT pg_temp.id('v', n), pg_temp.ev('resource_created'), pg_temp.id('n', 1 + n % 60),
       h.anchor_table, h.anchor_id,
       jsonb_build_object('resource_id', pg_temp.id('r', n), 'title', 'Title ' || n),
       now() - (50001 - n) * interval '5 minutes', now() - (50001 - n) * interval '5 minutes'
  FROM generate_series(1, 50000) n JOIN kb_resource_homes h ON h.resource_id = pg_temp.id('r', n);

-- The admin ledger: p2's shares and grants in turn, of other people's contexts (c41..c300) and, one in
-- ten, of a context team 36 owns. Written as the ledger's own writers write them, anchored to nothing.
INSERT INTO kb_events (id, event_type_id, emitter_entity_id, payload, "references", occurred_at, created)
SELECT pg_temp.id('u', n), pg_temp.ev(CASE WHEN n % 2 = 0 THEN 'context_share_changed' ELSE 'grant_created' END),
       pg_temp.id('n', 2),
       CASE WHEN n % 2 = 0
            THEN jsonb_build_object('context_id', x.context, 'team_id', x.team, 'act', 'shared', 'actor', pg_temp.id('p', 2))
            ELSE jsonb_build_object('subject_table', 'kb_contexts', 'subject_id', x.context,
                                    'principal_table', 'kb_teams', 'principal_id', x.team, 'can_read', true,
                                    'granted_by_profile_id', pg_temp.id('p', 2)) END,
       jsonb_build_array(
         jsonb_build_object('rel', 'subject', 'target', jsonb_build_object('kind', 'kb_contexts', 'id', x.context)),
         jsonb_build_object('rel', CASE WHEN n % 2 = 0 THEN 'subject' ELSE 'principal' END,
                            'target', jsonb_build_object('kind', 'kb_teams', 'id', x.team))),
       now() - n * interval '10 minutes', now() - n * interval '10 minutes'
  FROM generate_series(1, 200000) n
 CROSS JOIN LATERAL (SELECT pg_temp.id('c', CASE WHEN n % 20 IN (1, 2) THEN 311 + n % 10 ELSE 41 + n % 260 END) AS context,
                            pg_temp.id('t', 1 + (n / 2) % 14) AS team) x;

INSERT INTO kb_edges (id, source_table, source_id, target_table, target_id, edge_kind, label,
                      home_anchor_table, home_anchor_id, asserted_by_event_id, last_event_id, created)
SELECT pg_temp.id('e', (n - 1) * 2 + j), 'kb_resources', pg_temp.id('r', n), 'kb_resources',
       pg_temp.id('r', CASE WHEN j = 2 AND n BETWEEN 2 AND 200 THEN 1
                            ELSE 1 + (n::bigint * j * 7919) % 22000 END),
       'leads_to', CASE j WHEN 1 THEN 'advances' ELSE 'rel' || n % 5 END,
       h.anchor_table, h.anchor_id, pg_temp.id('w', n), pg_temp.id('w', n),
       now() - n * interval '1 minute'
  FROM generate_series(1, 22000) n CROSS JOIN generate_series(1, 2) j
  JOIN kb_resource_homes h ON h.resource_id = pg_temp.id('r', n);

-- One goal, r10, has 1,000 tasks of the large context advancing it.
INSERT INTO kb_edges (id, source_table, source_id, target_table, target_id, edge_kind, label,
                      home_anchor_table, home_anchor_id, asserted_by_event_id, last_event_id)
SELECT pg_temp.id('o', n), 'kb_resources', pg_temp.id('r', n * 6), 'kb_resources', pg_temp.id('r', 10), 'leads_to', 'advances',
       'kb_contexts', pg_temp.id('c', 1), pg_temp.id('w', n), pg_temp.id('w', n)
  FROM generate_series(1, 1000) n;

-- r1 derives from r401, that from r402, and so on for 16 steps.
INSERT INTO kb_edges (id, source_table, source_id, target_table, target_id, edge_kind, label,
                      home_anchor_table, home_anchor_id, asserted_by_event_id, last_event_id)
SELECT pg_temp.id('d', n), 'kb_resources', pg_temp.id('r', CASE n WHEN 1 THEN 1 ELSE 399 + n END),
       'kb_resources', pg_temp.id('r', 400 + n), 'express', 'derived_from',
       'kb_contexts', pg_temp.id('c', 1), pg_temp.id('w', n), pg_temp.id('w', n)
  FROM generate_series(1, 16) n;

-- Bodies. Every resource has one block; its words come from 400 shared documents of a few hundred
-- words each, which costs a search what distinct ones would and takes a fraction of the time to make.
CREATE TEMP TABLE doc AS
SELECT d, string_agg(pg_temp.wd(floor(exp(random() * ln(20000)))::int), ' ') AS body
  FROM generate_series(0, 399) d, generate_series(1, 700) w GROUP BY d;
ALTER TABLE doc ADD v tsvector;
UPDATE doc SET v = setweight(to_tsvector('english', body), 'D');
-- The word index is dropped for the load and rebuilt from its own definition: filled row by row it
-- takes most of this file's time.
CREATE TEMP TABLE word_index AS
SELECT indexname, indexdef FROM pg_indexes
 WHERE tablename = 'kb_resource_search_index' AND indexdef LIKE '%USING gin%';
DO $$ DECLARE i record; BEGIN
  FOR i IN SELECT * FROM word_index LOOP EXECUTE format('DROP INDEX %I', i.indexname); END LOOP;
END $$;
INSERT INTO kb_resource_search_index (resource_id, search_vector)
SELECT pg_temp.id('r', n), setweight(to_tsvector('english', pg_temp.wd(1 + n % 900)), 'A') || d.v
  FROM generate_series(1, 50000) n JOIN doc d ON d.d = n % 400;
DO $$ DECLARE i record; BEGIN
  FOR i IN SELECT * FROM word_index LOOP EXECUTE i.indexdef; END LOOP;
END $$;
INSERT INTO kb_content_blocks (id, resource_id, seq, genesis_event_id, last_event_id, current_revision_id)
SELECT pg_temp.id('b', n), pg_temp.id('r', n), 0, pg_temp.id('v', n), pg_temp.id('v', n), pg_temp.id('s', n)
  FROM generate_series(1, 22000) n;
-- A charter's blocks each carry a role.
INSERT INTO kb_properties (id, owner_table, owner_id, property_key, property_value, asserted_by_event_id, last_event_id)
SELECT gen_random_uuid(), 'kb_content_blocks', b.id, 'block_role', '"statement"', b.genesis_event_id, b.genesis_event_id
  FROM kb_cogmaps m JOIN kb_content_blocks b ON b.resource_id = m.telos_resource_id;
INSERT INTO kb_block_revisions (id, block_id, block_body_hash, chunk_count)
SELECT pg_temp.id('s', n), pg_temp.id('b', n), md5('x' || n), 1 FROM generate_series(1, 22000) n;
INSERT INTO kb_block_content (block_revision_id, content, content_hash)
SELECT pg_temp.id('s', n), 'Body of ' || n, md5('x' || n) FROM generate_series(1, 22000) n;
-- 3,000 chunks carry a vector: building the vector index is the slowest part of this file.
INSERT INTO kb_chunks (id, block_id, resource_id, chunk_index, content_hash, embedding)
SELECT pg_temp.id('k', n), pg_temp.id('b', n), pg_temp.id('r', n), 0, md5('x' || n),
       CASE WHEN n % 7 = 0 AND n <= 21000 THEN
         (SELECT array_agg(random() - 0.5)::vector FROM generate_series(1, 768) WHERE n > 0) END
  FROM generate_series(1, 22000) n;
INSERT INTO kb_chunk_content (chunk_id, content)
SELECT pg_temp.id('k', n), 'Body of ' || n FROM generate_series(1, 22000) n;

-- Citations: every block cites two resources, the first blocks a third. One finding in four had every
-- citation audited by the reader two years ago, before the block or its sources last changed.
INSERT INTO kb_block_provenance (block_id, source_kind, source_id, contributed_by_event_id, accretion_seq)
SELECT pg_temp.id('b', n), 'resource', pg_temp.id('r', 1 + (n::bigint * 7919 + j) % 22000), pg_temp.id('v', n), j
  FROM generate_series(1, 22000) n, generate_series(1, 3) j WHERE j < 3 OR n <= 200;
INSERT INTO kb_citation_audits (block_id, source_kind, source_id, value, reason, audited_by_event_id, audited_by_profile_id, created)
SELECT p.block_id, p.source_kind, p.source_id, 0.8, 'checked', pg_temp.id('v', n + p.accretion_seq - 1), pg_temp.id('p', 1),
       now() - interval '2 years'
  FROM generate_series(1, 21997, 4) n
  JOIN kb_block_provenance p ON p.block_id = pg_temp.id('b', n);

-- Regions: five each in c1, c2 and the reader's maps, 200 members each.
INSERT INTO kb_cogmap_regions (id, cogmap_id, lens_id, centroid, salience, telos_alignment, reference_standing,
                               centrality, content_cohesion, internal_tension, label, member_count,
                               asserted_by_event_id, last_event_id, home_anchor_table, home_anchor_id)
SELECT pg_temp.id('g', a * 5 + g), CASE WHEN a >= 2 THEN pg_temp.id('m', a - 1) END,
       (SELECT id FROM kb_cogmap_lenses WHERE name = CASE WHEN a >= 2 THEN 'telos-default' ELSE 'workflow-default' END
         ORDER BY id LIMIT 1),
       (SELECT array_agg(random() - 0.5)::vector FROM generate_series(1, 768) WHERE a + g >= 0),
       random(), random(), random(), random(), random(), random(), 'region ' || g, 200,
       pg_temp.id('v', 1), pg_temp.id('v', 49000 + a * 5 + g),
       CASE WHEN a >= 2 THEN 'kb_cogmaps' ELSE 'kb_contexts' END,
       CASE WHEN a >= 2 THEN pg_temp.id('m', a - 1) ELSE pg_temp.id('c', a + 1) END
  FROM generate_series(0, 15) a, generate_series(0, 4) g;
INSERT INTO kb_cogmap_region_members (region_id, member_table, member_id, affinity)
SELECT pg_temp.id('g', a * 5 + g), 'kb_resources',
       pg_temp.id('r', CASE a WHEN 0 THEN 0 WHEN 1 THEN 10000 ELSE 14000 + a * 100 END + g * 200 + x), random()
  FROM generate_series(0, 15) a, generate_series(0, 4) g, generate_series(1, 200) x;

-- Blobs (one in ten has an edge to a resource), artifacts and invocations.
INSERT INTO kb_blobs (id, content_hash, blob_pathname, content_type, content_bytes, asserted_by_event_id, last_event_id,
                      home_table, home_id, owner_profile_id, originator_profile_id)
SELECT pg_temp.id('l', n), md5('l' || n), 'blobs/' || n, 'text/plain', 100, pg_temp.id('v', n), pg_temp.id('v', n),
       'kb_contexts', pg_temp.id('c', 1 + n % 60), pg_temp.id('p', 1), pg_temp.id('p', 1)
  FROM generate_series(1, 500) n;
INSERT INTO kb_edges (id, source_table, source_id, target_table, target_id, edge_kind, label,
                      home_anchor_table, home_anchor_id, asserted_by_event_id, last_event_id)
SELECT pg_temp.id('f', n), 'kb_resources', pg_temp.id('r', n), 'kb_blobs', pg_temp.id('l', n), 'near', 'derivation_source',
       'kb_contexts', pg_temp.id('c', 1), pg_temp.id('v', n), pg_temp.id('v', n)
  FROM generate_series(10, 500, 10) n;
INSERT INTO kb_data_artifacts (id, resource_id, kind_owner_table, kind_owner_id, artifact_kind, intent, content_hash,
                               content_bytes, asserted_by_event_id, last_event_id)
SELECT pg_temp.id('a', n), pg_temp.id('r', 1 + n % 50), 'kb_teams', pg_temp.id('t', 1), 'measurement', 'member',
       md5('a' || n), 20, pg_temp.id('v', n), pg_temp.id('v', n)
  FROM generate_series(1, 500) n;
INSERT INTO kb_data_artifact_content (artifact_id, content, content_hash)
SELECT pg_temp.id('a', n), jsonb_build_object('n', n), md5('a' || n) FROM generate_series(1, 500) n;
INSERT INTO kb_data_artifact_shapes (id, home_anchor_table, home_anchor_id, kind_owner_table, kind_owner_id, artifact_kind,
                                     schema, enforcement, shape_version, asserted_by_event_id, last_event_id)
VALUES (pg_temp.id('z', 1), 'kb_contexts', pg_temp.id('c', 1), 'kb_teams', pg_temp.id('t', 1), 'measurement',
        '{"type":"object"}', 'advisory', 1, pg_temp.id('v', 1), pg_temp.id('v', 1));
INSERT INTO kb_invocations (id, opened_by_event_id, trigger_kind, originating_cogmap_id, scoped_entity_id,
                            telos_resource_id, opened_at)
SELECT pg_temp.id('i', n), pg_temp.id('v', n), 'manual', pg_temp.id('m', 1 + n % 14), pg_temp.id('n', 1),
       pg_temp.id('r', 15001), now() - n * interval '1 hour'
  FROM generate_series(1, 500) n;

RESET session_replication_role;
RESET synchronous_commit;
