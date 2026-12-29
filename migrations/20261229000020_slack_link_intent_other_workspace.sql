-- The link confirmation page says whether the Slack user is from the workspace it names.
--
-- `slack_principal_id` carries the workspace the app is installed in, which in a channel shared
-- between workspaces is not always the user's own. This column says whether it is. Like the names
-- `20261229000010` added, it is for the page and nothing else: no read may key on it.
--
-- It goes when the row goes. A person erasure finds the row through the subject's Slack link or
-- vaulted grant. An attempt for an account not linked yet names no profile, so its answer, its
-- expiry or a disconnect removes it.
--
-- lock_timeout: as in `20261229000010`, the migration fails rather than queueing mentions' writes
-- behind its ACCESS EXCLUSIVE lock, and the operator runs it again.

SET LOCAL lock_timeout = '500ms';

ALTER TABLE kb_slack_link_intents
    ADD COLUMN slack_user_from_other_workspace BOOLEAN;

COMMENT ON COLUMN kb_slack_link_intents.slack_user_from_other_workspace IS
$c$Whether the Slack user belongs to a workspace other than the one the app is installed in. Shown on
the confirmation page. NULL when the mention agent could not tell, which the page says.$c$;

SELECT declare_migration(
    20261229000020,
    'additive',
    'Adds the nullable column kb_slack_link_intents.slack_user_from_other_workspace. A binary '
    'without this change neither reads nor writes it.'
);
