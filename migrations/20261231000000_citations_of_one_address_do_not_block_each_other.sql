-- Two writes that cite the same web addresses no longer wait for each other, or deadlock.
--
-- Citing an address updated its one shared `kb_remote_sources` row, so a write held every address it
-- cited, against every other write, until it committed. Two writes that cited the same addresses in
-- different orders could each hold a row the other needed; Postgres then ended one of them.
--
--   * `_upsert_remote_source` looks the address up first and holds its row FOR KEY SHARE, which other
--     citers share. It writes only when the address is missing.
--   * `_insert_block_provenance` resolves a block's addresses in one fixed order, then records the
--     citations in the order they were given. Sharing cannot help two writes that each add the same
--     new addresses: the second to add one waits for the first to commit.
--
-- What a later edit must keep:
--   * the lookup's lock. `_resource_erasure_apply_redaction` deletes an address nobody cites, after
--     locking it FOR UPDATE (20261015100020). KEY SHARE is the weakest lock that makes it wait for a
--     citer, and a citer wait for it. An unlocked lookup could return a row about to be deleted;
--   * the lookup's `enable_seqscan = off`, which CREATE OR REPLACE drops unless it is restated. A plan
--     made while the table held a few rows reads all of it, and a connection keeps that plan as the
--     table grows, so a write adding many addresses would read every one for each it adds;
--   * the update on conflict, which returns the id of a row another write added after the lookup;
--   * the order citations are recorded in. Reads that sort by `accretion_seq` leave ties in it;
--   * between two spellings of one address, the first given is the one stored.
--
-- Both bodies are otherwise the live definitions. Additive: CREATE OR REPLACE at identical signatures.

CREATE OR REPLACE FUNCTION public._upsert_remote_source(p_uri text)
 RETURNS uuid
 LANGUAGE plpgsql
 SET enable_seqscan TO 'off'
AS $function$
DECLARE v_id uuid; v_key text := normalize_remote_uri(p_uri);
BEGIN
    SELECT r.id INTO v_id FROM kb_remote_sources r
     WHERE r.uri_normalized = v_key
       FOR KEY SHARE;
    IF FOUND THEN
        RETURN v_id;
    END IF;
    INSERT INTO kb_remote_sources (uri, uri_normalized)
    VALUES (p_uri, v_key)
    ON CONFLICT (uri_normalized) DO UPDATE SET uri = kb_remote_sources.uri
    RETURNING id INTO v_id;
    RETURN v_id;
END;
$function$;

COMMENT ON FUNCTION _upsert_remote_source(text) IS
'The kb_remote_sources id of a web address, adding the address if it is new. The row stays locked to '
'the end of the transaction, so an erasure cannot delete it before the citation commits. Citers of an '
'address already there share that lock. A caller that resolves several takes them in one fixed order, '
'as _insert_block_provenance does.';

CREATE OR REPLACE FUNCTION public._insert_block_provenance(p_block uuid, p_event uuid, p_incorporated jsonb, p_carried boolean DEFAULT false)
 RETURNS void
 LANGUAGE plpgsql
AS $function$
DECLARE v_inc jsonb; v_kind text; v_val text; v_source_id uuid; v_n int; v_remote_ids uuid[];
BEGIN
    IF p_incorporated IS NULL OR jsonb_typeof(p_incorporated) <> 'array' THEN
        RETURN;
    END IF;
    -- Every address first, in one order for every writer: two writes adding the same new ones cannot deadlock.
    v_remote_ids := array_fill(NULL::uuid, ARRAY[jsonb_array_length(p_incorporated)]);
    FOR v_n, v_val IN
        SELECT a.n, a.inc #>> '{source,value}'
          FROM jsonb_array_elements(p_incorporated) WITH ORDINALITY AS a(inc, n)
         WHERE a.inc #>> '{source,kind}' = 'remote'
         ORDER BY normalize_remote_uri(a.inc #>> '{source,value}') COLLATE "C", a.n
    LOOP
        v_remote_ids[v_n] := _upsert_remote_source(v_val);
    END LOOP;
    FOR v_inc, v_n IN SELECT a.inc, a.n FROM jsonb_array_elements(p_incorporated) WITH ORDINALITY AS a(inc, n) LOOP
        v_kind := v_inc #>> '{source,kind}';
        v_val  := v_inc #>> '{source,value}';
        IF v_kind = 'remote' THEN
            v_source_id := v_remote_ids[v_n];              -- URL → minted/looked-up kb_remote_sources id
        ELSE
            v_source_id := v_val::uuid;                    -- resource/event: the value IS the id
        END IF;
        INSERT INTO kb_block_provenance
            (block_id, source_kind, source_id, contributed_by_event_id, accretion_seq, is_carried)
        VALUES (p_block, v_kind::provenance_source_kind, v_source_id, p_event, (v_inc ->> 'seq')::int,
                coalesce((v_inc ->> 'carried')::boolean, p_carried))
        ON CONFLICT (block_id, source_kind, source_id, contributed_by_event_id) DO NOTHING;
    END LOOP;
END;
$function$;

SELECT declare_migration(
    20261231000000,
    'additive',
    'Replaces the bodies of _upsert_remote_source and _insert_block_provenance at identical signatures. '
    'They record the same rows and return the same ids; only the locks taken on kb_remote_sources, and how '
    'an address is looked up, change. '
    'No table, column, constraint or grant changes.'
);
