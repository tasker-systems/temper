-- A keyed body append writes once, however many times it is sent (issue #1548).
--
-- An append says what to add, not what the body should become, so sending it again adds it again. A
-- caller that lost the answer to one cannot tell whether it landed. This table remembers the keys of
-- appends that landed. The row is written in the append's own transaction, under the resource's writer
-- lock, so a key is here exactly when its append is in the body.
--
-- What a later edit must keep:
--   * the lookup names the caller. Another caller's key on the same resource is not found, and its
--     existence is not told;
--   * `request_hash` covers the key as well as the request, so equal appends under different keys do
--     not show as equal;
--   * no text is stored. Both hashes stay after a resource is erased, as content hashes elsewhere do.
CREATE TABLE kb_body_append_keys (
    resource_id     UUID        NOT NULL REFERENCES kb_resources(id) ON DELETE CASCADE,
    profile_id      UUID        NOT NULL REFERENCES kb_profiles(id) ON DELETE CASCADE,
    idempotency_key UUID        NOT NULL,
    request_hash    TEXT        NOT NULL,
    body_token      TEXT        NOT NULL,
    created         TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (resource_id, profile_id, idempotency_key)
);

COMMENT ON TABLE kb_body_append_keys IS
    'The keys of body appends that landed, per resource and caller. A repeat of one writes nothing.';
COMMENT ON COLUMN kb_body_append_keys.request_hash IS
    'SHA-256 of the key and the update it came with, expectations left out. A different update under the same key is refused.';
COMMENT ON COLUMN kb_body_append_keys.body_token IS
    'Token of the body the append left, answered again on a repeat.';

SELECT declare_migration(
    20261230160000,
    'additive',
    'New table kb_body_append_keys. No existing function, view or query names it, and only an update that carries an idempotency_key writes it, so an older binary runs unchanged.'
);
