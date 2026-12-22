-- An authorization-code flow can be fronted by an upstream OpenID Connect provider as well as by a
-- SAML IdP.
--
-- `pending_oidc` is the status of a flow created at /oauth/authorize while an OIDC connector is
-- active (kb_oidc_idp). It is distinct from `pending_saml` so each upstream's callback binds only
-- the flows it started: the SAML ACS binds `pending_saml` and the OIDC callback binds
-- `pending_oidc`, never the other's.
--
-- `upstream_nonce` and `upstream_code_verifier` hold the OIDC nonce and the PKCE verifier this
-- authorization server presents to the upstream provider for one flow. Both are written at
-- /oauth/oidc/login, read at /oauth/oidc/callback, and cleared when the flow's code is bound.
-- They are NULL on every SAML flow.
--
-- lock_timeout: both ALTERs take ACCESS EXCLUSIVE on kb_oauth_flow, which every authorize, callback
-- and token request writes. Waiting behind a long-running transaction that holds a lock on the
-- table would queue every one of those requests behind this ALTER. Bounded, the migration fails
-- instead, the deploy step fails with it, and the operator runs it again.

SET LOCAL lock_timeout = '500ms';

ALTER TABLE kb_oauth_flow
    ADD COLUMN upstream_nonce TEXT,
    ADD COLUMN upstream_code_verifier TEXT;

ALTER TABLE kb_oauth_flow
    DROP CONSTRAINT kb_oauth_flow_status_check,
    ADD CONSTRAINT kb_oauth_flow_status_check
        CHECK (status IN ('pending_saml', 'pending_oidc', 'code_issued', 'consumed'));

COMMENT ON COLUMN kb_oauth_flow.upstream_nonce IS
$c$The OIDC nonce sent to the upstream provider for this flow, compared with the id_token nonce at
the callback. NULL on SAML flows, and cleared once a code is bound.$c$;

COMMENT ON COLUMN kb_oauth_flow.upstream_code_verifier IS
$c$The PKCE code_verifier this authorization server presents to the upstream token endpoint for
this flow. NULL on SAML flows, and cleared once a code is bound.$c$;

SELECT declare_migration(
    20261222000020,
    'additive',
    'Adds the nullable columns kb_oauth_flow.upstream_nonce and kb_oauth_flow.upstream_code_verifier, '
    'and widens kb_oauth_flow_status_check to admit pending_oidc. Every value the constraint admitted '
    'before is still admitted, and a binary without this change writes neither column nor the new '
    'status, so it behaves as before.'
);
