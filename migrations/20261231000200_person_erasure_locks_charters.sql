-- A person erasure takes a charter's locks before it reads or empties the charter.
--
-- Resource erasure refuses a map's charter, so the person act empties one homed in the person's
-- contexts itself. It now takes for it the locks resource erasure takes for the rest, so a write to
-- the charter is either before the act, and emptied with it, or after it.
--
-- Two functions are replaced, each its live definition with these steps changed:
--   * principal_erasure_execute (20261202000040): the charters' locks, before the plan;
--   * _erasure_apply_redaction (20261230160000): arms (2)-(5a) and (11) empty the charters the record
--     names (charters_held), by id. They reached them through the estate's homes.
--
-- What a later edit must keep:
--   * the order: a charter's act queue, then its row, in id order, before any other lock the act
--     takes. A writer of the charter holds its queue and row before the person's profile and entity,
--     and the act updates both of those after this;
--   * the plan is read under those locks, and names no charter the act does not hold;
--   * the arms empty nothing the act does not hold. What enters the estate after the plan is left
--     whole, counted for the operator (erasure_service::estate_stragglers), and reached by the act
--     run again.

CREATE OR REPLACE FUNCTION public.principal_erasure_execute(p_subject uuid, p_operator uuid, p_emitter uuid, p_request_ref uuid)
 RETURNS jsonb
 LANGUAGE plpgsql
 SET search_path TO 'public', 'pg_temp'
 SET lock_timeout TO '0'
AS $function$
DECLARE
    v_plan     jsonb;
    v_targets  jsonb;
    v_hashes   text[] := '{}';
    v_row      jsonb;
    v_bid uuid; v_rel boolean; v_path text;
    v_i        integer;
    v_ev       uuid;
    v_out      jsonb;
    v_erasures jsonb := '[]'::jsonb;
    v_refs     jsonb;
    v_estate   uuid[];
    v_rid      uuid;
    v_erased   boolean;
    v_homed    boolean;
    v_raced    integer := 0;
    v_payload  jsonb;
    v_cid      uuid;
    v_cpayload jsonb;
    v_cev      uuid;
    v_ctx_erase  uuid[];
    v_ctx_fields jsonb;
    v_eid      uuid;
    v_edge_erasures jsonb := '[]'::jsonb;
    v_n        integer;
    v_edges_raced integer := 0;
    v_reached  uuid[];
    v_held     uuid[] := '{}';
BEGIN
    -- The request reference is the correlation id of every event the act appends: the resource
    -- erasures' events, the strikes and the completion. Replay finds the act's span by it (D7).
    IF p_request_ref IS NULL THEN
        RAISE EXCEPTION 'principal_erasure_execute: p_request_ref is required';
    END IF;


    -- ── The charters' locks, before anything of them is read. Resource erasure refuses a charter,
    --    so the act empties it itself (_erasure_apply_redaction), and takes for it the locks that
    --    act takes: the act queue, then the row, in id order. Held to commit, they settle what the
    --    plan reads of a charter: its home and its hashes.
    --
    --    First in the act, while it holds nothing a charter's writer can wait for: that writer may
    --    be past its events, with the subject's profile and entity rows locked.
    --
    --    A charter can enter the estate while the act waits here. The plan reads the estate again,
    --    and is made again after taking the locks of any charter it names that the act does not
    --    hold; each pass adds one at least. ───────────────────────────────────────────────────
    LOOP
        FOR v_rid IN
            SELECT h.resource_id FROM kb_resource_homes h
             WHERE h.anchor_table = 'kb_contexts'
               AND h.anchor_id IN (SELECT _erasure_estate_contexts(p_subject))
               AND EXISTS (SELECT 1 FROM kb_cogmaps m WHERE m.telos_resource_id = h.resource_id)
               AND h.resource_id <> ALL(v_held)
             ORDER BY h.resource_id
        LOOP
            PERFORM pg_advisory_xact_lock(_resource_act_queue_key(v_rid));
            PERFORM 1 FROM kb_resources r WHERE r.id = v_rid FOR UPDATE;
            v_held := v_held || v_rid;
        END LOOP;

        -- ONE computation per act. The existence RAISE lives in the plan (its message keeps the
        -- act's voice); the Rust gate resolves existence before either door is reached.
        v_plan := principal_erasure_survey_plan(p_subject);
        EXIT WHEN v_held @> ARRAY(SELECT jsonb_array_elements_text(v_plan->'charters')::uuid);
    END LOOP;
    v_targets := v_plan->'targets';
    -- The plan's hash array comes back out IN ORDER (ORDINALITY makes the order load-bearing,
    -- not incidental): it is the redacted set the event carries.
    v_hashes := (SELECT coalesce(array_agg(h ORDER BY ord), '{}')
                   FROM jsonb_array_elements_text(v_plan->'redacted_hashes')
                        WITH ORDINALITY AS t(h, ord));

    -- ── The resource erasures (R5, 2c): every `erase` and `complete` resource, in the plan's
    --    resource-id order, through resource_erasure_execute itself, so each is that act whole:
    --    its edge folds, its resource_erased record, its body and its ledger rewrite. No blob list
    --    is passed: the strike loop below strikes every live blob homed in the estate. Each takes
    --    its own resource's locks as it reaches it, in id order, so two person acts cannot
    --    deadlock on them. A raise from any of them (a raced fold or remote source) aborts the
    --    whole act; the service retries it.
    --
    --    The plan was read before any of these locks, so each resource is decided again under its
    --    own: the act queue, then the row, the order resource_erasure_execute itself takes them,
    --    as resource_field_scrub_execute and block_history_scrub_execute do (both locks are
    --    re-entrant in this transaction). A resource another act erased completely
    --    since the plan, or one moved out of the estate since, is skipped and counted; the kind
    --    recorded is the state found here, not the plan's prediction. ─────────────────────────
    v_estate := ARRAY(SELECT jsonb_array_elements_text(v_plan->'estate_contexts')::uuid);
    FOR v_row IN
        SELECT r FROM jsonb_array_elements(v_plan->'resources') r
         WHERE r->>'disposition' IN ('erase', 'complete')
    LOOP
        v_rid := (v_row->>'resource_id')::uuid;
        PERFORM pg_advisory_xact_lock(_resource_act_queue_key(v_rid));
        SELECT r.erased_at IS NOT NULL,
               EXISTS (SELECT 1 FROM kb_resource_homes h
                        WHERE h.resource_id = r.id AND h.anchor_table = 'kb_contexts'
                          AND h.anchor_id = ANY(v_estate))
          INTO v_erased, v_homed
          FROM kb_resources r WHERE r.id = v_rid
           FOR UPDATE;
        IF NOT coalesce(v_homed, false)
           OR (v_erased AND resource_erasure_completion_fields(v_rid) = '[]'::jsonb) THEN
            v_raced := v_raced + 1;
            CONTINUE;
        END IF;
        v_out := resource_erasure_execute(v_rid, p_operator, p_emitter, p_request_ref, '{}'::uuid[]);
        -- Keyed `resource` and `event`, never `resource_id`: the completion payload carries no
        -- key a trail function joins on (the D2 shape), so no resource's trail ever reaches it.
        v_erasures := v_erasures || jsonb_build_array(jsonb_build_object(
            'resource', v_rid,
            'event',    v_out->>'event_id',
            'kind',     CASE WHEN v_erased THEN 'completion' ELSE 'erasure' END));
    END LOOP;
    IF v_raced > 0 THEN
        v_targets := v_targets || jsonb_build_array(jsonb_build_object(
            'target',  'kb_resources',
            'outcome', v_raced || ' estate resource(s) erased or moved by another act after the plan; skipped'));
    END IF;

    -- ── The edge erasures: every edge homed in an estate context whose text is not yet erased,
    --    live or folded before the act, through edge_erasure_execute, so each is that unit whole:
    --    a live edge's fold, its edge_erased record, its body and its ledger rewrite. A folded
    --    edge is erased without a new fold.
    --
    --    After every resource erasure, so the selection reads what they left: each folds every
    --    edge touching its resource, nulls its label and sets its owned properties to their
    --    sentinels (steps 9c and 9d of _resource_erasure_apply_redaction), and rewrites the
    --    edge's trail, which is inside the resource's: _resource_erasure_trail_scope reads the
    --    edge's events by edge_id, its owned properties' events, and every event with the
    --    resource as source or target, so its phantom re-assertions too. Such an edge is then
    --    complete by _edge_erasure_complete, the one test the unit raises `already erased` on, so
    --    the completeness check below is the exclusion of the edges a resource erasure of this act
    --    already erased: the selection and the unit cannot disagree. The selection passes over an
    --    edge touching a resource this act erased (kind `erasure`) before that test, which derives
    --    the edge's whole trail under the edge locks: it would answer true for each. A resource
    --    this act completed (kind `completion`) is not passed over: the completion pass folds
    --    nothing, so a live edge touching it is the step's, and the test decides it.
    --
    --    The edges are locked FOR UPDATE in id order, and each is decided under its lock. The
    --    order is not global across the two loops: a resource erasure above has already locked
    --    the edges touching its resource. So two person acts whose estates share edges, or the act
    --    and a writer of two edges, can deadlock; Postgres aborts one side with 40P01, and the
    --    service retries it.
    --
    --    The selection reads the plan's estate, so an edge is homed in the estate again under its
    --    lock (_edge_homed_in_estate, the unit's own check): an edge whose context has left the
    --    estate since the plan is skipped and counted, as the resource loop skips a resource
    --    moved out. Its records' estate_of is the subject, tombstoned below in this transaction:
    --    the owner check runs at commit (edge_erasure_requires_an_erased_owner), and reads each
    --    record's edge folded and homed in the estate again then.
    --
    --    The step does not lock the edge's home context, so the reads of its home can disagree:
    --    a context_reassign moving the context out of the estate after this check and committing
    --    before the act's context lock below aborts the act, in the unit's home check (`not homed
    --    in the estate`), at the unit's UPDATE kb_events (kb_events_append_only's edge arm reads
    --    the home again), or at commit (the owner check). None is retried: the service answers 500,
    --    nothing the act did persists, and the act run again leaves that context's edges, this
    --    check reading the live estate (ruling 12 of decision 01a1f6e8-81bd-758c-be87-a6824b66352a).
    --    ────────────────────────────────────────────────────────────────────────────────────────
    v_reached := ARRAY(SELECT (x ->> 'resource')::uuid FROM jsonb_array_elements(v_erasures) x
                        WHERE x ->> 'kind' = 'erasure');
    FOR v_eid IN
        SELECT e.id FROM kb_edges e
         WHERE e.home_anchor_table = 'kb_contexts'
           AND e.home_anchor_id = ANY(v_estate)
           AND NOT (e.source_table = 'kb_resources' AND e.source_id = ANY(v_reached))
           AND NOT (e.target_table = 'kb_resources' AND e.target_id = ANY(v_reached))
         ORDER BY e.id
           FOR UPDATE
    LOOP
        -- A complete edge (one another act already erased, or one touching a resource this act
        -- completed) is passed over before the home check, so it is never counted as skipped.
        CONTINUE WHEN _edge_erasure_complete(v_eid);
        IF NOT _edge_homed_in_estate(v_eid, p_subject) THEN
            v_edges_raced := v_edges_raced + 1;
            CONTINUE;
        END IF;
        v_out := edge_erasure_execute(v_eid, p_subject, p_operator, p_emitter, p_request_ref);
        v_edge_erasures := v_edge_erasures || jsonb_build_array(jsonb_build_object(
            'edge',  v_eid,
            'event', v_out->>'event_id'));
    END LOOP;
    -- The plan's predicted entry is replaced in place with the count erased here, the strike
    -- loop's pattern, and dropped at zero; a count the plan did not predict is appended. The
    -- edges skipped for their home are counted in their own entry.
    v_n := jsonb_array_length(v_edge_erasures);
    v_i := (SELECT t.ord - 1 FROM jsonb_array_elements(v_targets) WITH ORDINALITY AS t(x, ord)
             WHERE t.x ? 'would_erase_edges' ORDER BY t.ord LIMIT 1);
    IF v_i IS NOT NULL AND v_n = 0 THEN
        v_targets := v_targets - v_i;
    ELSIF v_i IS NOT NULL THEN
        v_targets := jsonb_set(v_targets, ARRAY[v_i::text], jsonb_build_object(
            'target',  'kb_edges',
            'outcome', _principal_erasure_edges_outcome(v_n)));
    ELSIF v_n > 0 THEN
        v_targets := v_targets || jsonb_build_array(jsonb_build_object(
            'target',  'kb_edges',
            'outcome', _principal_erasure_edges_outcome(v_n)));
    END IF;
    IF v_edges_raced > 0 THEN
        v_targets := v_targets || jsonb_build_array(jsonb_build_object(
            'target',  'kb_edges',
            'outcome', v_edges_raced || ' edge(s) homed in a context that left the estate '
                       || 'after the plan; skipped'));
    END IF;

    -- ── The strike loop: the plan's would-strike rows, IN ORDER, through the wrapper —
    -- per-row blob_delete('blob_erased', …) events exactly as before (the pairing with the
    -- completion is a fact, D1). Each structured entry is replaced IN PLACE with the prose
    -- built from the WRAPPER'S verdict — authoritative at strike time; the plan's
    -- released_would_be was a prediction and is discarded here.
    FOR v_i IN 0 .. jsonb_array_length(v_targets) - 1 LOOP
        v_row := v_targets->v_i->'would_strike';
        IF v_row IS NOT NULL THEN
            SELECT blob_id, released, pathname
              INTO v_bid, v_rel, v_path
              FROM blob_delete('blob_erased',
                               jsonb_build_object('blob_id', (v_row->>'blob_id')::uuid),
                               p_emitter,
                               p_correlation => p_request_ref);
            v_targets := jsonb_set(v_targets, ARRAY[v_i::text],
                jsonb_build_object(
                    'target',  'kb_blobs',
                    'outcome', blob_strike_outcome_text(v_rel, v_path)));
        END IF;
    END LOOP;

    -- ── The estate contexts are locked here, FOR NO KEY UPDATE, after the resource erasures, the
    --    edge step and the strikes, and before anything reads them for the record (R7).
    --    context_rename, context_retire, context_restore and context_reassign take the same row
    --    lock before they read the row, so one that arrives once the act holds it waits for the act
    --    and then finds the context erased; without it, a rename could land a real name back on an
    --    erased context, or a retirement write a real slug onto the ledger after the rewrite below.
    --    In id order, so two person acts do not deadlock on it.
    --
    --    Not at the act's start. A standalone resource erasure takes its resource's act queue, then
    --    its row, then its edges, and then, in steps (7) and (7b) of
    --    _resource_erasure_apply_redaction, an UPDATE of its home context's row (NO KEY UPDATE)
    --    when the context holds a shape watermark or a telos centroid. An act holding that context
    --    from its start and queued on the same resource closes a cycle: the act waits on the
    --    queue the standalone act holds, which waits on the context row the act holds. Taken here,
    --    after every resource and edge lock the act takes, the lock is behind them, as the
    --    standalone act's own context write is. The resource erasures above can still meet a
    --    standalone one on the pair: one whose step (7) or (7b) wrote a context's row holds it while
    --    the act queues on the next resource homed there. Postgres breaks that with 40P01 and the
    --    services retry both acts. A field scrub and a block history scrub take their resource's
    --    act queue and row in the same order, and neither writes a context row
    --    (_block_history_scrub_apply calls _resource_erasure_apply_redaction with a block set,
    --    which returns before step (4)), so neither closes that cycle.
    --
    --    So the estate can change between the plan and this lock: context_reassign moves a context
    --    out until the act first holds its row. For such a context the act's halves follow
    --    different estates (ruling 11 of decision 01a1f6e8-81bd-758c-be87-a6824b66352a, (a)):
    --      * the ledger rewrites follow the live estate: the edge step skips the edges its
    --        resource erasures did not reach (_edge_homed_in_estate), and _principal_erasure_redacted_fields leaves its earlier
    --        names and slugs (_principal_erasure_context_events reads the live estate);
    --      * the projection erasure follows the plan: the resource loop erases its resources (it
    --        re-checks a resource's home against the plan's estate), and
    --        _principal_erasure_contexts_to_erase gives it a context_erased, which retires it and
    --        sets its name and slug to the sentinels.
    PERFORM 1 FROM kb_contexts c
      WHERE c.id = ANY(v_estate)
      ORDER BY c.id
        FOR NO KEY UPDATE;
    v_ctx_erase  := _principal_erasure_contexts_to_erase(v_estate);
    -- The retention snapshot is the plan's: the policy as it stood when the act read it, recorded
    -- below so the redaction and replay keep exactly that.
    v_ctx_fields := _principal_erasure_redacted_fields(p_subject, v_estate, v_plan->'retained');

    -- ── The ONE completion event (D1), last in the record (2c, 2d). NULL-anchored (admin);
    -- emitter = the OPERATOR. It names the estate it reached (the redaction reads it back from
    -- here), the resource erasures it ran, in order, and the charters it holds. References carry
    -- the subject, the request, each resource erasure and then each edge erasure (rel `erasure`).
    -- The edge erasures are references only: the payload's keys are unchanged.
    v_refs := jsonb_build_array(
        jsonb_build_object('rel','subject',
            'target', jsonb_build_object('kind','kb_profiles','id', p_subject)),
        jsonb_build_object('rel','request',
            'target', jsonb_build_object('kind','kb_events','id', p_request_ref)))
        || coalesce((SELECT jsonb_agg(jsonb_build_object('rel','erasure',
                         'target', jsonb_build_object('kind','kb_events','id', e->>'event'))
                         ORDER BY ord)
                       FROM jsonb_array_elements(v_erasures) WITH ORDINALITY AS t(e, ord)),
                    '[]'::jsonb)
        || coalesce((SELECT jsonb_agg(jsonb_build_object('rel','erasure',
                         'target', jsonb_build_object('kind','kb_events','id', e->>'event'))
                         ORDER BY ord)
                       FROM jsonb_array_elements(v_edge_erasures) WITH ORDINALITY AS t(e, ord)),
                    '[]'::jsonb);
    v_payload := jsonb_build_object(
        'subject_table',     'kb_profiles',
        'subject_id',        p_subject,
        'actor',             p_operator,
        'redacted_hashes',   to_jsonb(v_hashes),
        'targets',           v_targets,
        'estate_contexts',   v_plan->'estate_contexts',
        'resource_erasures', v_erasures,
        'charters_held',     v_plan->'charters',
        'redacted_fields',   v_ctx_fields,
        'retained',          v_plan->'retained');
    v_ev := _event_append(
        'principal_erased', p_emitter, NULL, NULL, v_payload,
        p_references => v_refs,
        p_correlation => p_request_ref);
    -- The act's leave to rewrite the estate contexts' ledger copies (R7): one
    -- kb_event_field_redactions row per (event, path), authority `principal`. Replay calls the same
    -- projector at the event's position.
    PERFORM _project_principal_erased_redactions(v_ev, v_payload);

    -- ── The identity arms, the charters' text and the watermarks: the ONE definition, reading the
    --    estate and the retained categories from the event just appended.
    PERFORM _erasure_apply_redaction(p_subject, v_hashes, v_ev);

    -- ── The custody closure (R7): one context_erased per estate context not yet erased, in id
    --    order. It retires the context and replaces its name and slug with the sentinels; replay
    --    re-applies the same projector, so the closure no longer rests on the verbatim restore of
    --    kb_contexts. The payload carries only the sentinels: no from_* field, so no real name or
    --    slug is written to the ledger. Emitter = the operator; correlation = the request.
    FOREACH v_cid IN ARRAY v_ctx_erase LOOP
        v_cpayload := jsonb_build_object('context_id', v_cid,
                                         'to_name',    'erased',
                                         'to_slug',    'erased-' || v_cid::text);
        v_cev := _event_append('context_erased', p_emitter, 'kb_contexts', v_cid, v_cpayload,
                               p_correlation => p_request_ref);
        PERFORM _project_context_erased(v_cev, v_cpayload);
    END LOOP;

    -- ── The ledger rewrite (R7): every estate context's earlier name and slug, to the same
    --    sentinels. One statement, after the tombstone above, which the verifier requires of the
    --    `principal` authority, and after the redaction rows it reads.
    UPDATE kb_events e
       SET payload = _principal_erasure_payload_redaction(e.id, t.name, e.payload, f.paths)
      FROM jsonb_to_recordset(v_ctx_fields) AS f(event uuid, paths jsonb),
           kb_event_types t
     WHERE e.id = f.event
       AND t.id = e.event_type_id;

    RETURN jsonb_build_object(
        'event_id',          v_ev,
        'redacted_hashes',   to_jsonb(v_hashes),
        'targets',           v_targets,
        'already_erased',    (v_plan->>'already_erased')::boolean,
        'estate_contexts',   v_plan->'estate_contexts',
        'resource_erasures', v_erasures,
        'charters_held',     v_plan->'charters',
        'retained',          v_plan->'retained');
END;
$function$;

COMMENT ON FUNCTION principal_erasure_execute(uuid, uuid, uuid, uuid) IS
$c$The person erasure act, in one transaction, from one plan (principal_erasure_survey_plan), read
once it holds the act queue and the row of every charter homed in the subject's estate: every
resource homed in the subject's estate (_erasure_estate_contexts) through resource_erasure_execute,
in id order; then every edge homed in the estate whose text is not yet erased
(_edge_erasure_complete), live or folded before the act, through edge_erasure_execute, in id order,
skipping and counting an edge whose context has left the estate since the plan; the strike of every
live blob homed in the estate; the one principal_erased record, which references each resource and
edge erasure; the identity arms (_erasure_apply_redaction), which empty those charters and tombstone the subject; and one
context_erased per estate context, with the ledger rewrite of their names and slugs. Runs with
lock_timeout = 0 and search_path = public, pg_temp whatever the session, role or database sets.
The estate contexts are locked after the strikes. A context reassigned out of the estate before
the act holds its row, and before the edge step finds an edge to erase homed in it, keeps the
edges its resource erasures did not reach and its earlier names and slugs on the ledger, while its
resources are erased and it is closed by context_erased. One reassigned out after the edge step
found such an edge aborts the act (in edge_erasure_execute's home check, at its UPDATE kb_events
in kb_events_append_only's edge arm, or at commit in edge_erasure_requires_an_erased_owner);
nothing persists, and the act run again completes. Content
committed into a retired estate context after the act is a fresh live row that this act does not
erase. Does not decide legality: the caller's system-admin gate is resolved before any
mutation.$c$;

CREATE OR REPLACE FUNCTION public._erasure_apply_redaction(p_subject uuid, p_hashes text[], p_event uuid)
 RETURNS void
 LANGUAGE plpgsql
AS $function$
DECLARE
    v_occurred timestamptz := (SELECT occurred_at FROM kb_events WHERE id = p_event);
    v_sentinel text := 'erased-' || p_subject::text;
    v_team     uuid;
    -- The estate the act recorded (D1 of the 2026-10-10 person-erasure design): the subject's
    -- @me contexts and their personal team's contexts, read from THIS event's payload, never
    -- re-derived. Live and replay therefore reach the same set whatever has happened to
    -- personal_of since. Required: no principal was erased before the key existed (Q5, ruled
    -- 2026-10-10, guarded by 20261021100000), so an event without it is a defect, not history.
    v_estate   uuid[] := (SELECT ARRAY(SELECT jsonb_array_elements_text(e.payload->'estate_contexts')::uuid)
                            FROM kb_events e
                           WHERE e.id = p_event AND e.payload ? 'estate_contexts');
    -- The charters the act holds the locks of, from the same event: what arms (2)-(5a) and (11)
    -- empty, and nothing else homed in the estate. A resource that entered it after the act's plan
    -- is not one of them; the act run again reaches it.
    v_charters uuid[] := (SELECT ARRAY(SELECT jsonb_array_elements_text(e.payload->'charters_held')::uuid)
                            FROM kb_events e
                           WHERE e.id = p_event AND e.payload ? 'charters_held');
    -- The categories the deployment's retention policy kept, read from THIS event's payload like
    -- the estate (20261023100000, R4): live and replay keep the same set whatever the policy says
    -- since. Required for the same reason the estate is: no principal_erased predates the key.
    v_chains   uuid[];
    v_pass     integer;
    v_retained jsonb := (SELECT e.payload -> 'retained' FROM kb_events e
                          WHERE e.id = p_event AND e.payload ? 'retained');
BEGIN
    IF v_estate IS NULL THEN
        RAISE EXCEPTION '_erasure_apply_redaction: event % records no estate_contexts', p_event;
    END IF;
    IF v_charters IS NULL THEN
        RAISE EXCEPTION '_erasure_apply_redaction: event % records no charters_held', p_event;
    END IF;
    IF v_retained IS NULL THEN
        RAISE EXCEPTION '_erasure_apply_redaction: event % records no retained categories', p_event;
    END IF;

    -- (1) The personal-team denormalization (D5 blind-spot row 1 — the only denormalization
    --     carrier Derivation C found). Found by kb_teams.personal_of, never by recomputing the
    --     slug: a personal team whose slug was held at genesis carries a `-N` suffix, and the
    --     team at the bare slug is someone else's (20261013100000). Scrubbed to the same
    --     derivation applied to the sentinel identity. The trigger is AFTER INSERT only, so
    --     this never re-fires.
    SELECT t.id INTO v_team FROM kb_teams t WHERE t.personal_of = p_subject;

    UPDATE kb_teams
       SET slug = 'personal-' || v_sentinel,
           name = v_sentinel || ' (personal)'
      WHERE id = v_team;

    -- Arms (2)-(5), (11) and (12)'s member arm reach by hash. Since 20261021100000 every estate
    -- resource but a charter has already been erased by resource erasure in this transaction,
    -- row by row, before this body runs, and the act's hashes are the charters' and the struck
    -- blobs' alone (D5). So for a husk these arms find nothing left to empty, and what they still
    -- do is empty the charters the act holds (D3). They reach those by id (v_charters), under the
    -- locks the act took before its plan.
    --
    -- (2) Chunk prose emptied BY HASH, hash kept (D3: emptied, not deleted — the CAS
    --     retention rule never fires) — GOVERNED HOMES ONLY (ruled 2026-09-10, decision
    --     01a08dc2): the hash is the record key, never the reach. A same-hash chunk in a
    --     home the subject does not govern keeps its prose; erasure never reaches beyond
    --     the estate its subject governs. The predicate is HOME-CUSTODY shaped, not
    --     authorship shaped: a resource homed in the subject's governed context but owned
    --     by a grantee is IN the estate (the ruling — the context wipes with the estate)
    --     and its content redacts; a same-hash row in a home the subject does not govern
    --     is never the subject's to erase.
    UPDATE kb_chunk_content cc
       SET content = ''
      FROM kb_chunks c
     WHERE cc.chunk_id = c.id
       AND c.content_hash = ANY(p_hashes)
       AND cc.content <> ''
       AND c.resource_id = ANY(v_charters);

    -- (3) Verbatim block bytes, same shape, same governed reach (the content row resolves
    --     to its resource through the revision chain). The stored hash follows the bytes in the
    --     same statement (20261127000010): the act's record of the hash is the event's
    --     `redacted_hashes` and kb_erased_content, never the emptied row.
    UPDATE kb_block_content
       SET content = '',
           content_hash = encode(sha256(''::bytea), 'hex')
      WHERE content_hash = ANY(p_hashes)
        AND content <> ''
        AND block_revision_id IN (
            SELECT br.id
              FROM kb_block_revisions br
              JOIN kb_content_blocks b ON b.id = br.block_id
             WHERE b.resource_id = ANY(v_charters));

    -- (4) Embeddings + provenance nulled TOGETHER — `embedding IS NULL` and
    --     `embedded_with IS NULL` can never disagree (20260713000040:84-87). Governed
    --     homes only: a same-hash chunk elsewhere keeps its vector and stays searchable.
    UPDATE kb_chunks
       SET embedding = NULL,
           embedded_with = NULL
      WHERE content_hash = ANY(p_hashes)
        AND embedding IS NOT NULL
        AND resource_id = ANY(v_charters);

    -- (4a) The heading trail nulled (20261020100000): header_path is authored heading prose,
    --      so a heading naming the subject is the subject's text like the chunk body (2). The
    --      resource act's D2.1 spelling (NULL, not ''). Same hash, same governed reach: a
    --      same-hash chunk elsewhere keeps its own trail.
    UPDATE kb_chunks
       SET header_path = NULL
      WHERE content_hash = ANY(p_hashes)
        AND header_path IS NOT NULL
        AND resource_id = ANY(v_charters);

    -- (5) Search vectors emptied wholesale for every hash-affected GOVERNED resource (the
    --     _rebuild_resource_search_vector site, 20260711000060:74-83): the vector folds
    --     title+body+meta, so a partial redaction would leave redacted terms searchable.
    --     Resources outside the governed homes keep their vectors — their content was
    --     never touched.
    UPDATE kb_resource_search_index si
       SET search_vector = ''
      WHERE si.resource_id IN (
            SELECT DISTINCT c.resource_id FROM kb_chunks c
             WHERE c.content_hash = ANY(p_hashes)
               AND c.resource_id = ANY(v_charters))
        AND si.search_vector <> '';

    -- (5a) The body-append keys of the charters held: a charter keeps its rows, so its digests
    --      would outlive the text emptied above. The rows stay, as after a scrub.
    UPDATE kb_body_append_keys k
       SET request_hash = NULL,
           body_token   = NULL
     WHERE k.request_hash IS NOT NULL
       AND k.resource_id = ANY(v_charters);

    -- (6) The erased-content set (D4): first admit keeps attribution — ON CONFLICT DO
    --     NOTHING is what makes a ledger-order rebuild byte-identical. The set remains the
    --     RECORD of what the act redacted (hash + admitting event); its former role as an
    --     instance-wide write-path oracle is retired (see block_mutate below).
    INSERT INTO kb_erased_content (content_hash, erased_by_event_id)
    SELECT h, p_event FROM unnest(p_hashes) AS h
    ON CONFLICT (content_hash) DO NOTHING;

    -- (6a) The operational identity arms (R3, 20261023100000). Each reaches its rows through the
    --      _erasure_subject_* selectors the plan reads. The invitation selector matches through the
    --      auth links' verified emails, which (9) destroys, so they run here, first. In a replay
    --      namespace these tables are empty, so the arms are no-ops there.
    --
    --      Invitations sent by the subject or addressed to them: the email and the token become
    --      the row's own sentinel (both are UNIQUE-scoped, so the sentinel is per row), and a
    --      pending one is revoked at the act's moment. The row stays: the team keeps its history.
    UPDATE kb_team_invitations i
       SET invited_email = 'erased-' || i.id::text,
           -- Random, not derived from the id: a token is the invitation's bearer secret, and one
           -- anyone could compute from the id would answer the preview door. Nothing replays it.
           token         = 'erased-' || gen_random_uuid()::text,
           revoked_at    = CASE WHEN i.status = 'pending' AND i.revoked_at IS NULL
                                THEN v_occurred ELSE i.revoked_at END
     WHERE i.id IN (SELECT _erasure_subject_invitations(p_subject))
       AND i.invited_email IS DISTINCT FROM 'erased-' || i.id::text;

    --      Login flows: transient, deleted. The refresh tokens are swept after the tombstone (7a).
    DELETE FROM kb_oauth_flow f
     WHERE f.id IN (SELECT _erasure_subject_oauth_flows(p_subject));

    --      The subject's connections (ruled 2026-10-10: homed in the estate, or the subject's own
    --      machine principal). Revoked in temper and the external binding emptied. The broker is not
    --      reached: tokens it already minted are not revoked at the provider (task
    --      01a128a4-5a16-7724-8e57-3dc2f2327f0f), and the record says so.
    UPDATE kb_connections c
       SET revoked_at     = COALESCE(c.revoked_at, v_occurred),
           credential     = NULL,
           observed_reach = NULL
     WHERE c.id IN (SELECT _erasure_subject_connections(p_subject, v_estate))
       AND (c.revoked_at IS NULL OR c.credential IS NOT NULL OR c.observed_reach IS NOT NULL);

    --      The subject's entities' launch metadata (model, platform, persona). The names are (10).
    UPDATE kb_entities en
       SET metadata = '{}'::jsonb
     WHERE en.profile_id = p_subject
       AND en.metadata <> '{}'::jsonb;

    --      Staged upload sessions (R2: staged bytes are content). Segments cascade.
    DELETE FROM kb_blob_uploads u
     WHERE u.id IN (SELECT _erasure_subject_uploads(p_subject, v_estate));

    -- (7) The tombstone (D5): identifiers nulled/sentinel'd, the UUID KEPT — it is the
    --     pseudonym. tombstoned_at is the admitting event's occurred_at, never now().
    UPDATE kb_profiles pr
       SET handle        = v_sentinel,
           display_name  = v_sentinel,
           email         = NULL,
           preferences   = '{}'::jsonb,
           tombstoned_at = COALESCE(pr.tombstoned_at, v_occurred)
      WHERE pr.id = p_subject;

    -- (7a) The subject's refresh tokens: live credentials, revoked and deleted with their replay
    --      evidence, which RESTRICTs a token's delete. When a policy keeps that evidence, the tokens
    --      stay as its referents: revoked, claims emptied, the hash replaced so no presented token
    --      can match one. Before (9), which unclaims the provider ids unbound tokens are matched by.
    --
    --      A rotation racing the act must not leave a successor (2026-10-11). The AS rotates in two
    --      statements with no transaction across them: it retires the presented token, then inserts
    --      the successor. So, in this order:
    --        * After the tombstone (7), whose row lock the successor's insert meets: an insert that
    --          locked the profile first commits before (7) proceeds and is swept below; one that
    --          comes after waits for this act and is refused by kb_oauth_refresh_tokens_refuse_erased
    --          once it sees the tombstone.
    --        * Every chain of the subject is ENDED (kb_oauth_refresh_chain_ends, the replay
    --          responder's marker), so storeRefreshToken and that trigger refuse any successor.
    --        * The sweep runs twice. The trigger locks a successor's predecessor for share, so the
    --          first sweep can wait on an insert in flight; the second statement takes a fresh
    --          snapshot and reaches the successor that committed meanwhile.
    v_chains := ARRAY(SELECT DISTINCT t.chain_id FROM kb_oauth_refresh_tokens t
                       WHERE t.id IN (SELECT _erasure_subject_refresh_tokens(p_subject)));
    INSERT INTO kb_oauth_refresh_chain_ends (chain_id, ended_at)
    SELECT c, v_occurred FROM unnest(v_chains) AS c
    ON CONFLICT (chain_id) DO NOTHING;
    FOR v_pass IN 1 .. 2 LOOP
        IF _erasure_retained_by(v_retained, 'credential-replay-evidence') IS NULL THEN
            DELETE FROM kb_oauth_refresh_replays r
             WHERE r.profile_id = p_subject
                OR r.chain_id = ANY(v_chains)
                OR r.token_id IN (SELECT _erasure_subject_refresh_tokens(p_subject));
            DELETE FROM kb_oauth_refresh_tokens t
             WHERE t.chain_id = ANY(v_chains)
                OR t.id IN (SELECT _erasure_subject_refresh_tokens(p_subject));
        ELSE
            UPDATE kb_oauth_refresh_tokens t
               SET revoked_at = COALESCE(t.revoked_at, v_occurred),
                   claims     = '{}'::jsonb,
                   token_hash = 'erased-' || t.id::text
             WHERE (t.chain_id = ANY(v_chains)
                    OR t.id IN (SELECT _erasure_subject_refresh_tokens(p_subject)))
               AND (t.claims <> '{}'::jsonb OR t.token_hash <> 'erased-' || t.id::text
                    OR t.revoked_at IS NULL);
        END IF;
    END LOOP;

    -- (8) The no-FK external identifiers (D5 blind-spot row 3): they identify the person
    --     through an EXTERNAL system, so the pseudonym break does not cover them — deleted,
    --     the slack_disconnect_service.rs:168,224 precedent. The principals resolve through
    --     the auth-link rows (auth_provider 'slack' — slack_link_service::SLACK_AUTH_PROVIDER).
    --     Since 20261023100000 also through the vault row's own profile_id (R3): a grant can
    --     outlive its link. Intents first, because the principals resolve through the vault.
    DELETE FROM kb_slack_link_intents i
      WHERE i.slack_principal_id IN (SELECT _erasure_subject_slack_principals(p_subject));

    DELETE FROM kb_slack_grant_vault v
      WHERE v.slack_principal_id IN (SELECT _erasure_subject_slack_principals(p_subject));

    -- (9) The auth-link identifiers (the manifest's identifier | full columns on
    --     kb_profile_auth_links): the email and the IdP's subject id identify the person
    --     DIRECTLY — the pseudonym break does not cover them, the same reasoning as the
    --     Slack stores above. They are unclaimed only HERE, after (8): the Slack-store
    --     deletes resolve their principals THROUGH auth_provider_user_id, so nulling first
    --     would leave the external stores standing over a destroyed lookup. email is
    --     nullable and NULLed; auth_provider_user_id is NOT NULL and sentineled — the D5
    --     nulled/sentinel'd split. THE SENTINEL IS THE ROW'S OWN ID ('erased-' || id): the
    --     kb_profiles derivation generalized, and unique by construction under
    --     kb_profile_auth_links_auth_provider_auth_provider_user_id_key, which two rows of
    --     one provider sharing a subject-keyed sentinel would violate. Every provider's
    --     rows, not just Slack's: the manifest declares the columns, not a provider.
    UPDATE kb_profile_auth_links l
       SET email                 = NULL,
           auth_provider_user_id = 'erased-' || l.id::text
      WHERE l.profile_id = p_subject
        AND (l.email IS NOT NULL OR l.auth_provider_user_id IS DISTINCT FROM 'erased-' || l.id::text);

    -- (9a) Free text about the subject (R3), unless a policy keeps the category (R4). After (7):
    --      the standing log admits this update only for a tombstoned subject.
    IF _erasure_retained_by(v_retained, 'standing-reasons') IS NULL THEN
        UPDATE kb_principal_standing_events s
           SET reason = NULL
         WHERE s.profile_id = p_subject AND s.reason IS NOT NULL;
    END IF;
    IF _erasure_retained_by(v_retained, 'join-request-notes') IS NULL THEN
        UPDATE kb_join_requests j
           SET message = NULL, decision_note = NULL
         WHERE j.requesting_profile_id = p_subject
           AND (j.message IS NOT NULL OR j.decision_note IS NOT NULL);
    END IF;
    IF _erasure_retained_by(v_retained, 'review-request-notes') IS NULL THEN
        UPDATE kb_principal_review_requests r
           SET message = NULL, decision_note = NULL
         WHERE r.profile_id = p_subject
           AND (r.message IS NOT NULL OR r.decision_note IS NOT NULL);
    END IF;

    -- (10) The subject's entities' names (manifest identifier | full: an agent-instance
    --      name may embed the person's name). Sentineled to 'erased-' || the entity's own
    --      id — the display_name sentinel derivation (the row's kept UUID is the
    --      pseudonym), and the ONLY per-row spelling that satisfies the
    --      (profile_id, name) UNIQUE grain: two of the subject's entities cannot share
    --      one subject-keyed sentinel. The entity UUIDs stay.
    UPDATE kb_entities en
       SET name = 'erased-' || en.id::text
      WHERE en.profile_id = p_subject
        AND en.name IS DISTINCT FROM 'erased-' || en.id::text;

    -- (11) The subject's own data-artifact content (manifest content | full). Artifacts are
    --      reached only through what points at them, so the reach is a join: the resource is a
    --      charter the act holds AND the kind is owned by the subject's profile. Emptied,
    --      never deleted — the artifact id, kb_data_artifacts.content_hash and
    --      kb_data_artifact_content.content_hash all stay, keeping the metadata/bytes split's
    --      hash-retention shape (D3). A team-kind or other-profile-kind artifact on the
    --      subject's governed resource is NOT the subject's data — the disposition-iii
    --      remainder the act's targets name, never struck here. NOT admitted to
    --      kb_erased_content: the set is the record of the act's redacted hashes, and no
    --      artifact consult site exists — the tombstone is what keeps the subject from
    --      re-committing.
    UPDATE kb_data_artifact_content dac
       SET content = '{}'::jsonb
      FROM kb_data_artifacts da
      WHERE dac.artifact_id = da.id
        AND da.kind_owner_table = 'kb_profiles'
        AND da.kind_owner_id = p_subject
        AND da.resource_id = ANY(v_charters)
        AND dac.content <> '{}'::jsonb;

    -- (12) The centroid sites MARKED for recompute (D5): the formation watermark nulled on
    --     every anchor whose live regions hold an ESTATE member, plus every estate context
    --     (their telos aggregates their goals). Keyed by home since 20261021100000, not by the
    --     act's hashes, which are now the charters' alone: every estate resource is erased,
    --     and resource erasure's own step (7) marks only a resource's home context and the maps
    --     holding it, never another principal's context whose region holds it.
    UPDATE kb_cogmaps m
       SET shape_materialized_event_id = NULL
      WHERE m.shape_materialized_event_id IS NOT NULL
        AND m.id IN (
            SELECT r.home_anchor_id
              FROM kb_cogmap_regions r
              JOIN kb_cogmap_region_members mem ON mem.region_id = r.id
             WHERE r.home_anchor_table = 'kb_cogmaps'
               AND NOT r.is_folded
               AND mem.member_table = 'kb_resources'
               AND mem.member_id IN (SELECT h.resource_id
                                      FROM kb_resource_homes h
                                     WHERE h.anchor_table = 'kb_contexts'
                                       AND h.anchor_id = ANY(v_estate)));

    UPDATE kb_contexts c
       SET shape_materialized_event_id = NULL
      WHERE c.shape_materialized_event_id IS NOT NULL
        AND ( c.id IN (
                SELECT r.home_anchor_id
                  FROM kb_cogmap_regions r
                  JOIN kb_cogmap_region_members mem ON mem.region_id = r.id
                 WHERE r.home_anchor_table = 'kb_contexts'
                   AND NOT r.is_folded
                   AND mem.member_table = 'kb_resources'
                   AND mem.member_id IN (SELECT h.resource_id
                                      FROM kb_resource_homes h
                                     WHERE h.anchor_table = 'kb_contexts'
                                       AND h.anchor_id = ANY(v_estate)))
            -- Every estate context, the personal team's included (R1).
            OR c.id = ANY(v_estate) );

    -- (13) The custody closure is no longer here. Since 20261022100000 the act appends one
    --      context_erased per estate context after this body, which retires the context and
    --      replaces its name and slug with sentinels, and replay re-applies it at its position.
END;
$function$;

COMMENT ON FUNCTION _erasure_apply_redaction(uuid, text[], uuid) IS
$c$The person act's identity redaction (20261023100000). Reads the estate, the charters held and the retained categories from its principal_erased event and raises without any of them. Every non-charter estate resource has already been erased by resource erasure in the same transaction, so the text, append-key and artifact arms empty only the charters held, whose locks the act has; kb_erased_content is first-admit refilled from the event's hashes. It sentinels the subject's invitations and revokes the pending ones, deletes their login flows and refresh tokens (keeping the tokens revoked and emptied when a policy keeps their replay evidence), revokes their connections in temper and empties the credentials, empties their entities' metadata, deletes their staged uploads, tombstones the profile, scrubs the personal team's slug and name, deletes the Slack stores reached through an auth link or the vault's own profile, unclaims the auth-link identifiers, nulls the standing, join and review free text a policy does not keep, sentinels the entity names, and nulls the formation watermark of every anchor whose live regions hold an estate member and of every estate context. Event-free and idempotent: the act calls it, and replay calls the same function at the event's position.$c$;

SELECT declare_migration(
    20261231000200,
    'additive',
    'CREATE OR REPLACE of principal_erasure_execute and _erasure_apply_redaction, signatures and results unchanged, and their COMMENTs. The act locks the charters it empties before it reads them, and empties those alone. No table, column, constraint or grant changes, so an older binary calls both as before.'
);
