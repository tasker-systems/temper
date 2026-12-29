/**
 * What the mentioning Slack account is called, for temper's confirmation page.
 *
 * That page asks a person to connect a Slack account to their temper profile, and an opaque
 * `slack:T…:U…` is not something a person recognises. temper-api holds no Slack credential, so the
 * names come from here, alongside the signed link-state and mint calls.
 *
 * **Best effort, always.** Every field is optional to temper, whose page shows the principal id
 * whatever arrives. A name that cannot be read in time is left out; it never delays or fails a
 * mention, and nothing here throws.
 *
 * eve can also resolve users itself (`messageContext.users`), but that puts names into the model's
 * context, which this needs nothing of.
 */

/** The optional name fields of temper-api's link-state and mint request bodies. */
export interface SlackNames {
  readonly slack_user_name?: string;
  readonly slack_workspace_name?: string;
  readonly slack_workspace_host?: string;
}

/** The one method of eve's Slack context this module calls. */
export interface SlackRequester {
  request(operation: string, body: unknown): Promise<{ readonly ok: boolean }>;
}

/** How long a mention waits for its names. */
export const NAMES_TIMEOUT_MS = 2_000;

interface Workspace {
  readonly teamId: string;
  readonly name?: string;
  readonly host?: string;
}

/** The installed workspace. One deployment serves exactly one, so one answer lasts the instance. */
let installed: Workspace | undefined;

/** For tests: forget the installed workspace. */
export function forgetWorkspace(): void {
  installed = undefined;
}

function text(value: unknown): string | undefined {
  return typeof value === "string" && value.trim() !== "" ? value : undefined;
}

function hostOf(url: unknown): string | undefined {
  try {
    return new URL(String(url)).hostname || undefined;
  } catch {
    return undefined;
  }
}

/** `auth.test` needs no scope: it describes the bot token's own workspace. */
async function workspace(slack: SlackRequester): Promise<Workspace | undefined> {
  if (installed) return installed;
  const res = (await slack.request("auth.test", {})) as Record<string, unknown>;
  const teamId = text(res.team_id);
  if (res.ok !== true || !teamId) return undefined;
  installed = { teamId, name: text(res.team), host: hostOf(res.url) };
  return installed;
}

/** `users.info` needs the `users:read` scope. Without it Slack answers `ok: false`: no name. */
async function userName(slack: SlackRequester, userId: string): Promise<string | undefined> {
  const res = (await slack.request("users.info", { user: userId })) as Record<string, unknown>;
  if (res.ok !== true) return undefined;
  const user = res.user as { profile?: Record<string, unknown>; name?: unknown } | undefined;
  return (
    text(user?.profile?.display_name) ?? text(user?.profile?.real_name) ?? text(user?.name)
  );
}

/** The lookup's answer, or `undefined` if it fails or outlasts {@link NAMES_TIMEOUT_MS}. */
async function inTime<T>(lookup: Promise<T | undefined>): Promise<T | undefined> {
  let timer: ReturnType<typeof setTimeout> | undefined;
  const late = new Promise<undefined>((resolve) => {
    timer = setTimeout(() => resolve(undefined), NAMES_TIMEOUT_MS);
  });
  try {
    return await Promise.race([lookup.catch(() => undefined), late]);
  } finally {
    clearTimeout(timer);
  }
}

/**
 * Look up the names for one mention.
 *
 * `teamId` is the message's team. The installed workspace is named only when the user belongs to
 * it: in a channel shared between workspaces a user from the other one also reaches this agent, and
 * naming ours beside their account would be wrong.
 */
export async function lookupNames(
  slack: SlackRequester,
  userId: string,
  teamId: unknown,
): Promise<SlackNames> {
  const [user, team] = await Promise.all([
    inTime(userName(slack, userId)),
    inTime(workspace(slack)),
  ]);
  const theirs = team && team.teamId === teamId ? team : undefined;
  return {
    ...(user && { slack_user_name: user }),
    ...(theirs?.name && { slack_workspace_name: theirs.name }),
    ...(theirs?.host && { slack_workspace_host: theirs.host }),
  };
}
