-- Sharing or unsharing a context, and binding or unbinding a cognitive map, leaves a ledger record
-- (issue #1522).
--
-- A `kb_team_contexts` or `kb_team_cogmaps` row is read reach: every member of the team, and of every
-- team beneath it, reads the context or the map. The same reach given as a `kb_access_grants` row
-- appends `grant_created`; these rows were a bare INSERT and DELETE, and neither table has an actor
-- or a time. This migration adds two admin event types and the one writer for each table, in the
-- shape of `_admin_team_parent_link_write` (20261109000010):
--
--   * `context_share_changed`       (`shared` / `unshared`), by `_admin_context_share_write`;
--   * `cogmap_team_binding_changed` (`bound` / `unbound`), by `_admin_cogmap_team_binding_write`.
--
-- The object and the team are BOTH `subject` references, as on `team_public_within_changed`, so the
-- subject axis answers for either side.
--
-- WHAT A LATER EDIT MUST NOT BREAK. The functions do not authorize: `TwoSidedAuthority` decides, in
-- Rust, before they are called. An act that changes no row records nothing. The events are
-- NULL-anchored, so no cognition read counts one; the steward still sees a share through
-- `steward_boundary_fingerprint`. Replay restores both tables from its input tables, never from
-- these events. Rows written before this migration stay unrecorded; nothing is backfilled.
--
-- The payload schema literals are the committed fixtures
-- `crates/temper-substrate/tests/fixtures/payloads/{context_share_changed,cogmap_team_binding_changed}.v1.schema.json`,
-- pinned by `the_migration_literal_matches_the_committed_fixture`.
INSERT INTO kb_event_types (name, payload_schema, schema_version, category) VALUES
  ('context_share_changed', $JS$
{
  "$schema": "https://json-schema.org/draft/2020-12/schema",
  "title": "ContextShareChanged",
  "description": "`context_share_changed` — a context shared into, or unshared from, a team (#1522). Written only\nby `_admin_context_share_write`, in the same statement as the `kb_team_contexts` row.\n\nA share is read reach: every member of the team, and of every team beneath it, reads the context.\nSo who opened it, and who closed it, is an authority record like a grant. Both the context and\nthe team are `subject` references, so whoever administers either side reads it. An act that\nchanges nothing (sharing twice, unsharing what is not shared) is not recorded.",
  "type": "object",
  "properties": {
    "act": {
      "$ref": "#/$defs/ContextShareAct"
    },
    "actor": {
      "$ref": "#/$defs/ProfileId"
    },
    "context_id": {
      "type": "string",
      "format": "uuid"
    },
    "team_id": {
      "type": "string",
      "format": "uuid"
    }
  },
  "required": [
    "context_id",
    "team_id",
    "act",
    "actor"
  ],
  "$defs": {
    "ContextShareAct": {
      "description": "What happened to a [`ContextShareChanged`] share.",
      "oneOf": [
        {
          "description": "The team gained read reach of the context.",
          "type": "string",
          "const": "shared"
        },
        {
          "description": "The team lost the read reach the share gave it.",
          "type": "string",
          "const": "unshared"
        }
      ]
    },
    "ProfileId": {
      "description": "A `kb_profiles.id` value.",
      "type": "string",
      "format": "uuid"
    }
  }
}
$JS$::jsonb, 1, 'admin'),
  ('cogmap_team_binding_changed', $JS$
{
  "$schema": "https://json-schema.org/draft/2020-12/schema",
  "title": "CogmapTeamBindingChanged",
  "description": "`cogmap_team_binding_changed` — a cognitive map bound to, or unbound from, a team (#1522).\nWritten only by `_admin_cogmap_team_binding_write`, in the same statement as the\n`kb_team_cogmaps` row.\n\nA binding is read reach, as a context share is, and one to an instance team also makes the map\nadmin-write. Both the map and the team are `subject` references. An act that changes nothing is\nnot recorded.",
  "type": "object",
  "properties": {
    "act": {
      "$ref": "#/$defs/CogmapTeamBindingAct"
    },
    "actor": {
      "$ref": "#/$defs/ProfileId"
    },
    "cogmap_id": {
      "type": "string",
      "format": "uuid"
    },
    "team_id": {
      "type": "string",
      "format": "uuid"
    }
  },
  "required": [
    "cogmap_id",
    "team_id",
    "act",
    "actor"
  ],
  "$defs": {
    "CogmapTeamBindingAct": {
      "description": "What happened to a [`CogmapTeamBindingChanged`] binding.",
      "oneOf": [
        {
          "description": "The map was bound to the team.",
          "type": "string",
          "const": "bound"
        },
        {
          "description": "The map was unbound from the team.",
          "type": "string",
          "const": "unbound"
        }
      ]
    },
    "ProfileId": {
      "description": "A `kb_profiles.id` value.",
      "type": "string",
      "format": "uuid"
    }
  }
}
$JS$::jsonb, 1, 'admin');

CREATE FUNCTION _admin_context_share_write(
    p_emitter     uuid,
    p_actor       uuid,
    p_act         text,
    p_context     uuid,
    p_team        uuid,
    p_correlation uuid DEFAULT NULL
) RETURNS boolean
LANGUAGE plpgsql
SET search_path = public, pg_temp
AS $$
DECLARE
    v_rows integer;
BEGIN
    IF p_act = 'shared' THEN
        INSERT INTO kb_team_contexts (context_id, team_id)
        VALUES (p_context, p_team)
        ON CONFLICT DO NOTHING;
    ELSIF p_act = 'unshared' THEN
        DELETE FROM kb_team_contexts WHERE context_id = p_context AND team_id = p_team;
    ELSE
        RAISE EXCEPTION '_admin_context_share_write: p_act must be shared or unshared, got %', p_act;
    END IF;
    GET DIAGNOSTICS v_rows = ROW_COUNT;
    IF v_rows = 0 THEN
        RETURN false;
    END IF;

    PERFORM _event_append(
        'context_share_changed', p_emitter, NULL, NULL,
        jsonb_build_object(
            'context_id', p_context,
            'team_id', p_team,
            'act', p_act,
            'actor', p_actor),
        p_references => jsonb_build_array(
            jsonb_build_object('rel', 'subject', 'target', jsonb_build_object('kind', 'kb_contexts', 'id', p_context)),
            jsonb_build_object('rel', 'subject', 'target', jsonb_build_object('kind', 'kb_teams', 'id', p_team))),
        p_correlation => p_correlation);
    RETURN true;
END;
$$;

COMMENT ON FUNCTION _admin_context_share_write(uuid, uuid, text, uuid, uuid, uuid) IS
$c$Insert (p_act = 'shared') or delete (p_act = 'unshared') one kb_team_contexts row and append its
context_share_changed admin event, atomically. Returns whether a row changed; when none did, nothing is
recorded. It NEVER AUTHORIZES: context_service::share and context_service::unshare
decide who may, before calling it.$c$;

CREATE FUNCTION _admin_cogmap_team_binding_write(
    p_emitter     uuid,
    p_actor       uuid,
    p_act         text,
    p_cogmap      uuid,
    p_team        uuid,
    p_correlation uuid DEFAULT NULL
) RETURNS boolean
LANGUAGE plpgsql
SET search_path = public, pg_temp
AS $$
DECLARE
    v_rows integer;
BEGIN
    IF p_act = 'bound' THEN
        INSERT INTO kb_team_cogmaps (cogmap_id, team_id)
        VALUES (p_cogmap, p_team)
        ON CONFLICT DO NOTHING;
    ELSIF p_act = 'unbound' THEN
        DELETE FROM kb_team_cogmaps WHERE cogmap_id = p_cogmap AND team_id = p_team;
    ELSE
        RAISE EXCEPTION '_admin_cogmap_team_binding_write: p_act must be bound or unbound, got %', p_act;
    END IF;
    GET DIAGNOSTICS v_rows = ROW_COUNT;
    IF v_rows = 0 THEN
        RETURN false;
    END IF;

    PERFORM _event_append(
        'cogmap_team_binding_changed', p_emitter, NULL, NULL,
        jsonb_build_object(
            'cogmap_id', p_cogmap,
            'team_id', p_team,
            'act', p_act,
            'actor', p_actor),
        p_references => jsonb_build_array(
            jsonb_build_object('rel', 'subject', 'target', jsonb_build_object('kind', 'kb_cogmaps', 'id', p_cogmap)),
            jsonb_build_object('rel', 'subject', 'target', jsonb_build_object('kind', 'kb_teams', 'id', p_team))),
        p_correlation => p_correlation);
    RETURN true;
END;
$$;

COMMENT ON FUNCTION _admin_cogmap_team_binding_write(uuid, uuid, text, uuid, uuid, uuid) IS
$c$Insert (p_act = 'bound') or delete (p_act = 'unbound') one kb_team_cogmaps row and append its
cogmap_team_binding_changed admin event, atomically. Returns whether a row changed; when none did, nothing is
recorded. It NEVER AUTHORIZES: cogmap_service::bind_team and cogmap_service::unbind_team
decide who may, before calling it.$c$;

COMMENT ON COLUMN kb_cogmaps.steward_boundary_fingerprint IS
    'Boundary cursor for the team-self-cognition steward, companion to steward_watermark_event_id: '
    'the steward_boundary_fingerprint(cogmap) digest of steward_team_contexts(cogmap) as a completed '
    'run observed it. NULL = never snapshotted, which steward_ingest_delta renders as '
    'boundary_moved = true — so no backfill is needed or wanted. Exists because the frame moves with '
    'no event the steward counts (a share is recorded only on the admin ledger, NULL-anchored).';

SELECT declare_migration(
    20261230145845,
    'additive',
    'Adds the context_share_changed and cogmap_team_binding_changed admin event types and the two '
    'functions that write or delete one kb_team_contexts or kb_team_cogmaps row together with its '
    'ledger record. Nothing existing calls them and no existing function, table or column changes, '
    'so a binary without this change keeps working and goes on sharing and binding unrecorded.'
);
