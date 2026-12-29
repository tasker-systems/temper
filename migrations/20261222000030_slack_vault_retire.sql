-- Retiring the Slack link's vaulted grants: one admin event type and two writers.
--
-- A Slack link vaults a refresh token from the identity provider the instance signs people in
-- through. When that provider is replaced, its tokens are revoked there and their vault rows
-- removed, while the identity binding (`kb_profile_auth_links`) is kept: the person stays linked
-- and authorizes again on their next mention.
--
-- `slack_vault_retire` carries a required `act`:
--
--   * `run_started`, appended by `_admin_slack_vault_retire_run_started` before the run sends any
--     token anywhere. It names the actor, the revocation endpoint, the client id, the cutoff and
--     how many grants are eligible. It has no subject. If it cannot be appended, nothing is sent.
--   * `grant_retired`, appended by `_admin_slack_vault_retire_grant` in the same statement that
--     deletes one vault row, after the endpoint answered success for its token. Its subject is the
--     profile that held the grant. The DELETE is held to the exact row the caller read: its id, the
--     ciphertext the caller sent, and the run's cutoff. A row resealed since (a new token), or
--     sealed at or after the cutoff, is kept, and the writer answers false and appends nothing:
--     kb_events is append-only, so a record of nothing would be permanent.
--
-- Every record of one run shares the run's correlation id. No record carries a token or a Slack
-- principal, and none spells `resource_id`, `block_id`, `edge_id` or `owner`, the keys the
-- element trail matches on by shape.
--
-- Neither writer authorizes. `slack_vault_retire_service` holds the system-admin proof and asks it
-- again under the governance lock on each writer's transaction.
--
-- The payload schema literal below is
-- `crates/temper-substrate/tests/fixtures/payloads/slack_vault_retire.v1.schema.json`, generated
-- from `payloads::SlackVaultRetire`, and `the_migration_literal_matches_the_committed_fixture`
-- pins the pair.

INSERT INTO kb_event_types (name, payload_schema, schema_version, category) VALUES
  ('slack_vault_retire', $JS$
{
  "$schema": "https://json-schema.org/draft/2020-12/schema",
  "title": "SlackVaultRetire",
  "description": "`slack_vault_retire` — a system admin retiring the Slack link's vaulted grants after the\nidentity provider they came from was replaced. Each refresh token is revoked at the revocation\nendpoint the admin names, and its vault row is then deleted; the identity bindings are kept.\n\n`act` says which record this is. A `run_started` record is appended before the run sends any\ntoken anywhere, so the ledger names the endpoint before the endpoint receives anything; it has\nno subject. A `grant_retired` record is written by the same statement that deletes one vault\nrow, after the endpoint answered success for its token; its subject is the profile that held\nthe grant. Every record of one run shares the run's correlation id. No record carries a token\nor a Slack principal.",
  "type": "object",
  "properties": {
    "act": {
      "$ref": "#/$defs/SlackVaultRetireAct"
    },
    "actor": {
      "description": "The system admin running the retirement.",
      "$ref": "#/$defs/ProfileId"
    },
    "client_id": {
      "description": "The client id the revocations are made under.",
      "type": "string"
    },
    "eligible": {
      "description": "On `run_started`: how many grants were last sealed before the cutoff.",
      "type": [
        "integer",
        "null"
      ],
      "format": "uint32",
      "minimum": 0
    },
    "revoke_url": {
      "description": "The revocation endpoint the tokens are sent to.",
      "type": "string"
    },
    "sealed_before": {
      "description": "The run's cutoff, RFC 3339: only grants last sealed before it are retired.",
      "type": "string"
    },
    "subject_id": {
      "description": "The profile that held the grant, on a `grant_retired` record; absent on `run_started`.",
      "type": [
        "string",
        "null"
      ],
      "format": "uuid"
    },
    "subject_table": {
      "description": "`kb_profiles` on a `grant_retired` record; absent on `run_started`.",
      "anyOf": [
        {
          "$ref": "#/$defs/AnchorTable"
        },
        {
          "type": "null"
        }
      ]
    }
  },
  "required": [
    "act",
    "actor",
    "revoke_url",
    "client_id",
    "sealed_before"
  ],
  "$defs": {
    "AnchorTable": {
      "description": "A polymorphic anchor/endpoint reference. Serializes table names exactly as the DDL spells them.",
      "type": "string",
      "enum": [
        "kb_contexts",
        "kb_cogmaps",
        "kb_resources",
        "kb_edges",
        "kb_content_blocks",
        "kb_teams",
        "kb_profiles",
        "kb_connections",
        "kb_machine_clients",
        "kb_blobs",
        "kb_events"
      ]
    },
    "ProfileId": {
      "description": "A `kb_profiles.id` value.",
      "type": "string",
      "format": "uuid"
    },
    "SlackVaultRetireAct": {
      "description": "Which record of a vault retirement a [`SlackVaultRetire`] is.",
      "oneOf": [
        {
          "description": "The run is about to send tokens to the endpoint.",
          "type": "string",
          "const": "run_started"
        },
        {
          "description": "One grant's token was revoked and its vault row deleted.",
          "type": "string",
          "const": "grant_retired"
        }
      ]
    }
  }
}
$JS$::jsonb, 1, 'admin');

CREATE FUNCTION _admin_slack_vault_retire_run_started(
    p_emitter        uuid,
    p_actor          uuid,
    p_revoke_url     text,
    p_client_id      text,
    p_sealed_before  timestamptz,
    p_eligible       integer,
    p_correlation    uuid
) RETURNS void
LANGUAGE plpgsql AS $$
BEGIN
    PERFORM _event_append(
        'slack_vault_retire', p_emitter, NULL, NULL,
        jsonb_build_object(
            'act',           'run_started',
            'actor',         p_actor,
            'revoke_url',    p_revoke_url,
            'client_id',     p_client_id,
            'sealed_before', to_jsonb(p_sealed_before),
            'eligible',      p_eligible),
        p_correlation => p_correlation);
END;
$$;

COMMENT ON FUNCTION _admin_slack_vault_retire_run_started(uuid, uuid, text, text, timestamptz, integer, uuid) IS
$c$Append the run_started slack_vault_retire admin event: the endpoint, client id, cutoff and
eligible count of a retirement run, before the run sends any token. It NEVER AUTHORIZES:
slack_vault_retire_service decides who may.$c$;

CREATE FUNCTION _admin_slack_vault_retire_grant(
    p_emitter        uuid,
    p_actor          uuid,
    p_vault_id       uuid,
    p_rt_ciphertext  bytea,
    p_revoke_url     text,
    p_client_id      text,
    p_sealed_before  timestamptz,
    p_correlation    uuid
) RETURNS boolean
LANGUAGE plpgsql AS $$
DECLARE
    v_profile uuid;
BEGIN
    -- `id` is the primary key, so at most one row matches.
    DELETE FROM kb_slack_grant_vault
     WHERE id = p_vault_id
       AND rt_ciphertext = p_rt_ciphertext
       AND updated_at < p_sealed_before
    RETURNING profile_id INTO v_profile;

    -- profile_id is NOT NULL, so a NULL here is exactly "no row was deleted".
    IF v_profile IS NULL THEN
        RETURN false;
    END IF;

    PERFORM _event_append(
        'slack_vault_retire', p_emitter, NULL, NULL,
        jsonb_build_object(
            'act',           'grant_retired',
            'subject_table', 'kb_profiles',
            'subject_id',    v_profile,
            'actor',         p_actor,
            'revoke_url',    p_revoke_url,
            'client_id',     p_client_id,
            'sealed_before', to_jsonb(p_sealed_before)),
        p_references => jsonb_build_array(
            jsonb_build_object('rel', 'subject', 'target',
                jsonb_build_object('kind', 'kb_profiles', 'id', v_profile))),
        p_correlation => p_correlation);
    RETURN true;
END;
$$;

COMMENT ON FUNCTION _admin_slack_vault_retire_grant(uuid, uuid, uuid, bytea, text, text, timestamptz, uuid) IS
$c$Delete one kb_slack_grant_vault row whose refresh token the caller has revoked, and append its
grant_retired slack_vault_retire admin event, atomically. Deletes only the row the caller read (id,
ciphertext) and only if it was last sealed before the cutoff; answers whether a row was deleted,
and emits only then. It NEVER AUTHORIZES: slack_vault_retire_service decides who may.$c$;

SELECT declare_migration(
    20261222000030,
    'additive',
    'Adds the slack_vault_retire admin event type and its two writers, '
    '_admin_slack_vault_retire_run_started and _admin_slack_vault_retire_grant. No existing table, '
    'column, constraint or function changes; a binary without this change behaves as before.'
);
