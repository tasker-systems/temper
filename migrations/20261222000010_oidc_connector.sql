-- The upstream OpenID Connect sign-in connector: one table, one active row, and one writer that a
-- system admin reaches through a door and that records every change on the admin ledger.
--
-- An instance running its own authorization server signs people in through an upstream identity
-- provider. `kb_saml_idp` holds a SAML upstream; this table holds an OpenID Connect one. With no
-- row, nothing reads it and the SAML path is unchanged. With an active row, `/oauth/authorize`
-- hands the browser to `/oauth/oidc/login` instead of `/oauth/saml/login`.
--
-- What a row pins, and what a later edit must not loosen:
--
--   * `issuer` is the upstream `iss`, compared byte for byte with every `id_token`. The upstream's
--     keys and endpoints are discovered from this issuer and nowhere else.
--   * `provider_tag` must equal the deployment's `AUTH_PROVIDER_NAME`, or sign-in through the
--     connector is refused. The API resolves a token's `sub` under that name, so the tag is what
--     keeps a connector from silently landing members on new profiles.
--   * `verified_email_sub_prefixes` lists the `sub` prefixes whose upstream `email_verified: true`
--     is believed. Empty believes none. A prefix is never the empty string, which would believe
--     every subject.
--   * No secret is stored. The upstream client secret lives in the deployment's environment, so a
--     database branch copied from production carries no credential.
--
-- At most one row is active (`kb_oidc_idp_one_active`). Inactive rows may be staged.
--
-- `_admin_oidc_connector_write` is the one writer: it changes the row and appends the
-- `oidc_connector_changed` admin event in one statement. It never authorizes;
-- `oidc_connector_service` holds the system-admin proof and re-asks it under the governance lock.
-- A direct INSERT bypasses the record, as direct database access bypasses every door.
--
-- The payload schema literal below is
-- `crates/temper-substrate/tests/fixtures/payloads/oidc_connector_changed.v1.schema.json`, and
-- `the_migration_literal_matches_the_committed_fixture` pins the pair.

CREATE TABLE kb_oidc_idp (
    connector_key               TEXT PRIMARY KEY
                                CHECK (connector_key ~ '^[a-z0-9][a-z0-9-]{0,62}$'),
    is_active                   BOOLEAN NOT NULL DEFAULT false,
    issuer                      TEXT NOT NULL CHECK (issuer ~ '^https://[^\s]+$'),
    client_id                   TEXT NOT NULL CHECK (client_id ~ '^\S+$'),
    provider_tag                TEXT NOT NULL CHECK (provider_tag ~ '^\S+$'),
    verified_email_sub_prefixes TEXT[] NOT NULL DEFAULT '{}'
                                CHECK (array_position(verified_email_sub_prefixes, NULL) IS NULL
                                       AND '' <> ALL (verified_email_sub_prefixes)),
    created                     TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated                     TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE UNIQUE INDEX kb_oidc_idp_one_active ON kb_oidc_idp ((true)) WHERE is_active;

COMMENT ON TABLE kb_oidc_idp IS
$c$The upstream OpenID Connect sign-in connector of an instance running its own authorization server.
At most one row is active; with none, sign-in goes to the SAML upstream. Written only by
_admin_oidc_connector_write, which records oidc_connector_changed. Holds no secret: the upstream client
secret is in the deployment's environment.$c$;
COMMENT ON COLUMN kb_oidc_idp.issuer IS
$c$The upstream iss, compared byte for byte with every id_token; discovery, keys and endpoints come from
this issuer only.$c$;
COMMENT ON COLUMN kb_oidc_idp.client_id IS
$c$The client id this instance presents to the upstream.$c$;
COMMENT ON COLUMN kb_oidc_idp.provider_tag IS
$c$Must equal the deployment's AUTH_PROVIDER_NAME, or sign-in through the connector is refused.$c$;
COMMENT ON COLUMN kb_oidc_idp.verified_email_sub_prefixes IS
$c$The sub prefixes whose upstream email_verified true is believed. Empty believes none.$c$;

INSERT INTO kb_event_types (name, payload_schema, schema_version, category) VALUES
  ('oidc_connector_changed', $JS$
{
  "$schema": "https://json-schema.org/draft/2020-12/schema",
  "title": "OidcConnectorChanged",
  "description": "`oidc_connector_changed` — the upstream OpenID Connect sign-in connector (`kb_oidc_idp`) was set\nor removed by a system admin. Written only by `_admin_oidc_connector_write`, in the same\nstatement as the row.\n\nThe active connector decides who may sign in to an instance running its own authorization\nserver, which upstream `iss` is trusted, under which provider tag its subjects resolve, and which\nsubjects' upstream email assertions are believed. So each change is an authority record. The\nrecord carries the row's values: as written on `set`, as they were on `removed`. It carries no\nsecret; the upstream client secret is held in the deployment's environment, never in the row.",
  "type": "object",
  "properties": {
    "act": {
      "$ref": "#/$defs/OidcConnectorAct"
    },
    "actor": {
      "anyOf": [
        {
          "$ref": "#/$defs/ProfileId"
        },
        {
          "type": "null"
        }
      ]
    },
    "client_id": {
      "description": "The client id this instance presents to the upstream.",
      "type": "string"
    },
    "connector_key": {
      "description": "The connector's key (`kb_oidc_idp.connector_key`).",
      "type": "string"
    },
    "is_active": {
      "description": "Whether the connector serves sign-in.",
      "type": "boolean"
    },
    "issuer": {
      "description": "The upstream issuer, exactly as an upstream `id_token` must carry it in `iss`.",
      "type": "string"
    },
    "provider_tag": {
      "description": "The provider tag the connector's subjects resolve under. Sign-in through the connector is\nrefused unless it equals the deployment's `AUTH_PROVIDER_NAME`.",
      "type": "string"
    },
    "verified_email_sub_prefixes": {
      "description": "The `sub` prefixes whose upstream `email_verified: true` is believed.",
      "type": "array",
      "items": {
        "type": "string"
      }
    }
  },
  "required": [
    "act",
    "connector_key",
    "issuer",
    "client_id",
    "provider_tag",
    "verified_email_sub_prefixes",
    "is_active"
  ],
  "$defs": {
    "OidcConnectorAct": {
      "description": "What happened to the connector in an [`OidcConnectorChanged`] record.",
      "oneOf": [
        {
          "description": "The connector was created or changed; the record carries its values as written.",
          "type": "string",
          "const": "set"
        },
        {
          "description": "The connector was removed; the record carries its values as they were.",
          "type": "string",
          "const": "removed"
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

CREATE FUNCTION _admin_oidc_connector_write(
    p_emitter      uuid,
    p_actor        uuid,
    p_act          text,
    p_key          text,
    p_issuer       text    DEFAULT NULL,
    p_client_id    text    DEFAULT NULL,
    p_provider_tag text    DEFAULT NULL,
    p_prefixes     text[]  DEFAULT NULL,
    p_active       boolean DEFAULT NULL,
    p_correlation  uuid    DEFAULT NULL
) RETURNS jsonb
LANGUAGE plpgsql
SET search_path = public, pg_temp
AS $$
DECLARE
    v_row    kb_oidc_idp;
    v_other  text;
    v_created boolean := false;
BEGIN
    -- Every writer takes the table lock first, so the one-active check below holds to commit and
    -- two concurrent activations cannot both pass it. The table holds a handful of rows and is
    -- written by an operator, never on a request path.
    LOCK TABLE kb_oidc_idp IN SHARE ROW EXCLUSIVE MODE;

    IF p_act = 'set' THEN
        IF p_issuer IS NULL OR p_client_id IS NULL OR p_provider_tag IS NULL
           OR p_prefixes IS NULL OR p_active IS NULL THEN
            RAISE EXCEPTION '_admin_oidc_connector_write: set needs every connector value';
        END IF;
        IF p_active THEN
            SELECT connector_key INTO v_other FROM kb_oidc_idp
             WHERE is_active AND connector_key <> p_key;
            IF FOUND THEN
                RETURN jsonb_build_object('outcome', 'another_active', 'active_key', v_other);
            END IF;
        END IF;
        SELECT * INTO v_row FROM kb_oidc_idp WHERE connector_key = p_key;
        IF FOUND AND v_row.issuer = p_issuer AND v_row.client_id = p_client_id
           AND v_row.provider_tag = p_provider_tag
           AND v_row.verified_email_sub_prefixes = p_prefixes
           AND v_row.is_active = p_active THEN
            RETURN jsonb_build_object('outcome', 'noop', 'connector', to_jsonb(v_row));
        END IF;
        v_created := NOT FOUND;
        INSERT INTO kb_oidc_idp AS t (connector_key, is_active, issuer, client_id, provider_tag,
                                      verified_email_sub_prefixes)
        VALUES (p_key, p_active, p_issuer, p_client_id, p_provider_tag, p_prefixes)
        ON CONFLICT (connector_key) DO UPDATE
           SET is_active = EXCLUDED.is_active,
               issuer = EXCLUDED.issuer,
               client_id = EXCLUDED.client_id,
               provider_tag = EXCLUDED.provider_tag,
               verified_email_sub_prefixes = EXCLUDED.verified_email_sub_prefixes,
               updated = now()
        RETURNING * INTO v_row;
    ELSIF p_act = 'removed' THEN
        DELETE FROM kb_oidc_idp WHERE connector_key = p_key RETURNING * INTO v_row;
        IF NOT FOUND THEN
            RETURN jsonb_build_object('outcome', 'absent');
        END IF;
    ELSE
        RAISE EXCEPTION '_admin_oidc_connector_write: p_act must be set or removed, got %', p_act;
    END IF;

    PERFORM _event_append(
        'oidc_connector_changed', p_emitter, NULL, NULL,
        jsonb_strip_nulls(jsonb_build_object(
            'act',                         p_act,
            'actor',                       p_actor,
            'connector_key',               v_row.connector_key,
            'issuer',                      v_row.issuer,
            'client_id',                   v_row.client_id,
            'provider_tag',                v_row.provider_tag,
            'verified_email_sub_prefixes', to_jsonb(v_row.verified_email_sub_prefixes),
            'is_active',                   v_row.is_active)),
        p_correlation => p_correlation);

    RETURN jsonb_build_object('outcome', 'changed', 'created', v_created,
                              'connector', to_jsonb(v_row));
END;
$$;

COMMENT ON FUNCTION _admin_oidc_connector_write(uuid, uuid, text, text, text, text, text, text[], boolean, uuid) IS
$c$Set (create or replace) or remove one kb_oidc_idp row and append its oidc_connector_changed admin
event, atomically. Activating a connector while another is active is refused (another_active) and
writes nothing. Answers jsonb {outcome, ...}; only outcome changed writes or emits. It NEVER
AUTHORIZES: oidc_connector_service decides who may.$c$;

SELECT declare_migration(
    20261222000010,
    'additive',
    'Adds the kb_oidc_idp table, the oidc_connector_changed admin event type and '
    '_admin_oidc_connector_write. No existing table, column, constraint or function changes. With '
    'no row nothing reads the table, so a binary without this change behaves as before.'
);
