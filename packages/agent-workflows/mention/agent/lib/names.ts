/**
 * What the mentioning Slack account is called, for temper's confirmation page.
 *
 * That page asks a person to connect a Slack account to their temper profile, and an opaque
 * `slack:T…:U…` is not something a person recognises. temper-api holds no Slack credential, so the
 * names come from here, alongside the signed link-state and mint calls.
 *
 * **Best effort, always.** Every field is optional to temper, whose page shows the principal id
 * whatever arrives. A name that cannot be read in time is left out, and nothing here throws.
 *
 * Every mention asks, because only temper knows whether the reply will need the names. So answers
 * are kept for a while per instance, refusals included, and a user's later mentions wait for nothing.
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
export const NAMES_TIMEOUT_MS = 1_000;

/** How long an answer is kept, and how long the lack of one is. */
export const KEEP_MS = 60 * 60_000;
export const KEEP_MISS_MS = 5 * 60_000;

/** The most answers one instance keeps. Past it, it starts again. */
const MAX_KEPT = 1_000;

interface Workspace {
  readonly name?: string;
  readonly host?: string;
}

const kept = new Map<string, { readonly value: unknown; readonly until: number }>();

/** For tests: forget every kept answer. */
export function forgetNames(): void {
  kept.clear();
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
  const res = (await slack.request("auth.test", {})) as Record<string, unknown>;
  return res.ok === true ? { name: text(res.team), host: hostOf(res.url) } : undefined;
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

/**
 * The kept answer for `key`, or `lookup`'s: `undefined` if it fails or outlasts the timeout. An
 * answer that comes too late for this mention is still kept for the next one.
 */
async function keep<T>(key: string, lookup: () => Promise<T | undefined>): Promise<T | undefined> {
  const hit = kept.get(key);
  if (hit && Date.now() < hit.until) return hit.value as T | undefined;

  const answer = lookup()
    .catch(() => undefined)
    .then((value) => {
      if (kept.size >= MAX_KEPT) kept.clear();
      kept.set(key, { value, until: Date.now() + (value === undefined ? KEEP_MISS_MS : KEEP_MS) });
      return value;
    });
  let timer: ReturnType<typeof setTimeout> | undefined;
  const late = new Promise<undefined>((resolve) => {
    timer = setTimeout(() => resolve(undefined), NAMES_TIMEOUT_MS);
  });
  const value = await Promise.race([answer, late]);
  clearTimeout(timer);
  return value;
}

/**
 * Look up the names for one mention.
 *
 * The workspace is the one this agent is installed in, and temper's page labels it that way: in a
 * channel shared between workspaces, a user from another one also reaches this agent.
 */
export async function lookupNames(slack: SlackRequester, userId: string): Promise<SlackNames> {
  const [user, team] = await Promise.all([
    keep(`user:${userId}`, () => userName(slack, userId)),
    keep("workspace", () => workspace(slack)),
  ]);
  return {
    ...(user && { slack_user_name: user }),
    ...(team?.name && { slack_workspace_name: team.name }),
    ...(team?.host && { slack_workspace_host: team.host }),
  };
}
