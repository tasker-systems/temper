-- The link confirmation page names the Slack account it is about to connect.
--
-- The page is shown minutes after the mention, in a browser, by an API that holds no Slack
-- credential. So the names the mention agent sends when it asks for a link URL are kept on that
-- link's intent row, and go when the row goes: at the person's answer, at expiry (the reaper), at
-- a disconnect, or at a person erasure. An erasure finds the row through the subject's Slack link or
-- vaulted grant. An attempt for an account not linked yet names no profile, so its answer,
-- its expiry or a disconnect removes it.
--
-- `slack_principal_id` carries the workspace the app is installed in, which in a channel shared
-- between workspaces is not always the user's own. `slack_user_from_other_workspace` says whether it
-- is.
--
-- All four are for the page and nothing else. They are NULL when the agent sent none, the page
-- renders without them, and no read may key on them: `slack_principal_id` is the identity.
--
-- `consumed_at` keeps its column and gains a precise meaning. A row it is set on has been opened by
-- a browser and waits for that person's answer; answering deletes the row. `expires_at` bounds
-- whichever of the two waits the row is in.
--
-- lock_timeout: the ALTER takes ACCESS EXCLUSIVE on a table every unlinked mention writes. Bounded,
-- the migration fails rather than queueing those writes behind it, and the operator runs it again.

SET LOCAL lock_timeout = '500ms';

ALTER TABLE kb_slack_link_intents
    ADD COLUMN slack_user_name TEXT,
    ADD COLUMN slack_workspace_name TEXT,
    ADD COLUMN slack_workspace_host TEXT,
    ADD COLUMN slack_user_from_other_workspace BOOLEAN;

COMMENT ON COLUMN kb_slack_link_intents.slack_user_name IS
$c$The Slack user's display name, which that user chose. Shown on the confirmation page; never an
identity. NULL when the mention agent sent none.$c$;

COMMENT ON COLUMN kb_slack_link_intents.slack_workspace_name IS
$c$The Slack workspace's display name. Shown on the confirmation page; never an identity. NULL when
the mention agent sent none.$c$;

COMMENT ON COLUMN kb_slack_link_intents.slack_workspace_host IS
$c$The Slack workspace's own host, for example acme.slack.com. Shown on the confirmation page; never
an identity. NULL when the mention agent sent none.$c$;

COMMENT ON COLUMN kb_slack_link_intents.slack_user_from_other_workspace IS
$c$Whether the Slack user belongs to a workspace other than the one the app is installed in. Shown on
the confirmation page. NULL when the mention agent could not tell, which the page says.$c$;

COMMENT ON COLUMN kb_slack_link_intents.consumed_at IS
$c$When a browser opened the link. NULL until then. Set, the row waits for that person's answer on
the confirmation page, and answering deletes it.$c$;

SELECT declare_migration(
    20261229000010,
    'additive',
    'Adds the nullable columns kb_slack_link_intents.slack_user_name, slack_workspace_name, '
    'slack_workspace_host and slack_user_from_other_workspace. A binary without this change neither reads nor writes them.'
);
