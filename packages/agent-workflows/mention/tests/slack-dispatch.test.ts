import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import type { LinkState } from "../agent/lib/link.js";
import type { MintOutcome } from "../agent/lib/mint.js";
import { forgetNames } from "../agent/lib/names.js";

/**
 * The dispatch fork in `onAppMention`: who gets a model turn, and who gets which sentence.
 *
 * `slackChannel` is stubbed to the identity function so the channel module hands back its own
 * config object and `onAppMention` is directly callable. `defaultSlackAuth` is stubbed too —
 * building a real one would mean constructing eve's whole inbound webhook surface, and
 * `identity.test.ts` already covers the auth-context forks.
 */
const { slackChannel, defineSlackRenderer, defaultSlackAuth, requestLinkState, requestMintedToken } =
  vi.hoisted(() => ({
    slackChannel: vi.fn((config: unknown) => config),
    // The identity function in eve too; `lib/events.ts` builds its renderer with it at import.
    defineSlackRenderer: vi.fn((renderer: unknown) => renderer),
    defaultSlackAuth: vi.fn(),
    requestLinkState: vi.fn<(p: string, names?: unknown) => Promise<LinkState>>(),
    requestMintedToken: vi.fn<(p: string, names?: unknown) => Promise<MintOutcome>>(),
  }));

vi.mock("eve/channels/slack", () => ({ slackChannel, defineSlackRenderer, defaultSlackAuth }));
vi.mock("../agent/lib/link.js", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../agent/lib/link.js")>()),
  requestLinkState,
}));
vi.mock("../agent/lib/mint.js", () => ({ requestMintedToken }));

/** The principal the whole pipeline is keyed on — 3 segments, never split. */
const PRINCIPAL = "slack:T012AB3CD:U024BE7LH";
const USER_ID = "U024BE7LH";

/** The re-link URL temper issues on the mint's `not_vaulted` refusal. */
const RELINK_URL = "https://temper.test/authorize/relink-456";
const NOT_VAULTED = { status: "refused", reason: "not_vaulted", authorize_url: RELINK_URL } as const;

/** A human `SessionAuthContext`, reduced to what the channel reads. */
function humanAuth() {
  return {
    principalId: PRINCIPAL,
    principalType: "user",
    authenticator: "slack-webhook",
    attributes: { user_id: USER_ID, team_id: "T012AB3CD" },
  };
}

/** A pre-dispatch `SlackContext`: `slack` + `thread`, and no `state`. */
function fakeCtx() {
  const request = vi.fn(async (_operation: string, _body: unknown) => ({ ok: true }));
  const post = vi.fn(async (_message: { text: string }) => undefined);
  return { ctx: { slack: { channelId: "C123", request }, thread: { post } }, request, post };
}

/** The text of every ephemeral delivered during a call. */
function ephemeralTexts(request: ReturnType<typeof fakeCtx>["request"]): string[] {
  return request.mock.calls
    .filter(([operation]) => operation === "chat.postEphemeral")
    .map(([, body]) => (body as { text: string }).text);
}

// eslint-disable-next-line @typescript-eslint/no-explicit-any
type AnyArgs = any;

/**
 * Drive one mention. Imported lazily so the module-level `vi.mock`s are installed first, and
 * so each test gets the config object built by the stubbed `slackChannel`.
 */
async function mention(ctx: unknown) {
  const channel = (await import("../agent/channels/slack.js")).default as AnyArgs;
  return channel.onAppMention(ctx as AnyArgs, { raw: { user_team: "T0PARTNER" } } as AnyArgs);
}

beforeEach(() => {
  forgetNames();
  defaultSlackAuth.mockReturnValue(humanAuth());
  requestLinkState.mockReset();
  requestMintedToken.mockReset();
});

afterEach(() => {
  vi.restoreAllMocks();
});

describe("onAppMention — the mint pre-flight", () => {
  // FAILS IF: a linked user with a live credential is still dropped (the pre-Beat-D
  // `return null`), or dispatched without `auth` — which would run the turn under no
  // identity and give the model no reach at all.
  it("DISPATCHES with the caller's auth when a token is minted", async () => {
    requestLinkState.mockResolvedValue({ status: "linked", handle: "j-cole-taylor" });
    requestMintedToken.mockResolvedValue({
      status: "token",
      access_token: "at-1",
      expires_at_ms: 1_784_505_600_000,
    });
    const { ctx, request } = fakeCtx();

    const result = await mention(ctx);

    expect(result).toEqual({ auth: humanAuth() });
    // No ephemeral on the happy path: the model's answer is the reply, delivered by the
    // `content.completed` override.
    expect(ephemeralTexts(request)).toEqual([]);
  });

  // FAILS IF: either call stops carrying the names temper's confirmation page shows, or
  // whether the user is from another workspace.
  it("sends the user's and workspace's names with both calls", async () => {
    requestLinkState.mockResolvedValue({ status: "linked", handle: "j-cole-taylor" });
    requestMintedToken.mockResolvedValue(NOT_VAULTED);
    const { ctx, request } = fakeCtx();
    request.mockImplementation(async (operation) =>
      operation === "auth.test"
        ? { ok: true, team: "Acme", team_id: "T012AB3CD", url: "https://acme.slack.com/" }
        : { ok: true, user: { profile: { display_name: "Dana" } } },
    );

    await mention(ctx);

    const names = {
      slack_user_name: "Dana",
      slack_workspace_name: "Acme",
      slack_workspace_host: "acme.slack.com",
      slack_user_from_other_workspace: true,
    };
    expect(requestLinkState).toHaveBeenCalledWith(PRINCIPAL, names);
    expect(requestMintedToken).toHaveBeenCalledWith(PRINCIPAL, names);
  });

  // FAILS IF: a not_vaulted user is DISPATCHED. That is the headline bug this fork exists to
  // prevent — the turn would die inside `getToken` and the user would get `turn.settled`'s
  // deliberately detail-free line instead of the one message that tells them what to do.
  it("never dispatches a not_vaulted user, and hands them the re-link URL instead", async () => {
    requestLinkState.mockResolvedValue({ status: "linked", handle: "j-cole-taylor" });
    requestMintedToken.mockResolvedValue(NOT_VAULTED);
    const { ctx, request, post } = fakeCtx();

    const result = await mention(ctx);

    expect(result).toBeNull();
    const [text] = ephemeralTexts(request);
    expect(text).toBeDefined();
    // The load-bearing content: retrying is futile, and here is the remedy — usable from Slack,
    // with no CLI round trip.
    expect(text).toMatch(/won't fix/i);
    expect(text).toContain(RELINK_URL);
    expect(text).not.toContain("temper slack disconnect");
    // Private, always. The URL is a credential and must not reach the channel.
    expect(post).not.toHaveBeenCalled();
  });

  // FAILS IF: a human refused on STANDING is DISPATCHED, or is told to re-link. Same
  // dispatch failure mode as above, plus the false-remedy bug: re-linking cannot move
  // principal standing, so `temper slack disconnect` here is advice that leads nowhere.
  it("never dispatches a standing-refused user, and names the ADMIN remedy", async () => {
    requestLinkState.mockResolvedValue({ status: "linked", handle: "j-cole-taylor" });
    requestMintedToken.mockResolvedValue({
      status: "refused",
      reason: "standing",
      refusal: { kind: "denied" },
    });
    const { ctx, request, post } = fakeCtx();

    const result = await mention(ctx);

    expect(result).toBeNull();
    const [text] = ephemeralTexts(request);
    expect(text).toMatch(/admin/i);
    expect(text).not.toContain("temper slack disconnect");
    expect(text).not.toContain("http");
    expect(post).not.toHaveBeenCalled();
  });

  // FAILS IF: the refusal replies are collapsed into one generic message. Each must differ,
  // so a shared "something went wrong" string — the tempting simplification — trips this even
  // though every individual reply still "says something".
  it("gives unlinked and each mint refusal a DISTINCT reply", async () => {
    const replies: string[] = [];

    requestLinkState.mockResolvedValue({
      status: "unlinked",
      authorize_url: "https://temper.test/authorize/abc123",
    });
    let harness = fakeCtx();
    await mention(harness.ctx);
    replies.push(...ephemeralTexts(harness.request));

    // One per REMEDY, which is the axis the copy splits on: re-link, admin-decides,
    // wait, our-bug, and the link-vanished race.
    const refusals = [
      NOT_VAULTED,
      { status: "refused", reason: "standing", refusal: { kind: "denied" } },
      { status: "refused", reason: "standing", refusal: { kind: "requested" } },
      { status: "refused", reason: "standing", refusal: { kind: "unrecognized_standing", raw: "x" } },
      { status: "refused", reason: "not_linked" },
    ] as const;

    requestLinkState.mockResolvedValue({ status: "linked", handle: "j-cole-taylor" });
    const errorSpy = vi.spyOn(console, "error").mockImplementation(() => {});
    for (const outcome of refusals) {
      requestMintedToken.mockResolvedValue(outcome);
      harness = fakeCtx();
      await mention(harness.ctx);
      replies.push(...ephemeralTexts(harness.request));
    }
    errorSpy.mockRestore();

    expect(replies).toHaveLength(refusals.length + 1);
    expect(new Set(replies).size).toBe(refusals.length + 1);
    // Exactly two carry a URL: unlinked (first link) and not_vaulted (re-link), each the URL
    // temper issued for it. No other refusal is fixed by linking, so a URL anywhere else is
    // invented or a false remedy.
    const withUrl = replies.filter((r) => r.includes("http"));
    expect(withUrl).toHaveLength(2);
    expect(withUrl[0]).toContain("https://temper.test/authorize/abc123");
    expect(withUrl[1]).toContain(RELINK_URL);
  });

  // FAILS IF: the mint is called with anything but the whole principal, or the pre-flight is
  // moved after the dispatch (in which case it would not run at all on this path).
  it("mints for the WHOLE principal before deciding", async () => {
    requestLinkState.mockResolvedValue({ status: "linked", handle: "j-cole-taylor" });
    requestMintedToken.mockResolvedValue(NOT_VAULTED);

    await mention(fakeCtx().ctx);

    expect(requestMintedToken).toHaveBeenCalledWith(PRINCIPAL, {});
  });

  // FAILS IF: the unlinked arm starts minting. `link-state` already said there is no link, so
  // a mint could only ever answer not_vaulted — a wasted signed call to the expensive route.
  it("does not mint for an unlinked user", async () => {
    requestLinkState.mockResolvedValue({
      status: "unlinked",
      authorize_url: "https://temper.test/authorize/abc123",
    });

    const result = await mention(fakeCtx().ctx);

    expect(result).toBeNull();
    expect(requestMintedToken).not.toHaveBeenCalled();
  });

  // FAILS IF: a mint transport failure escapes the try/catch. eve SWALLOWS a thrown handler,
  // so the symptom would be total silence — and a 401 here (mint secret drift) is exactly the
  // outage where silence is most expensive.
  it("says something when the mint call itself throws, and drops", async () => {
    vi.spyOn(console, "error").mockImplementation(() => {});
    requestLinkState.mockResolvedValue({ status: "linked", handle: "j-cole-taylor" });
    requestMintedToken.mockRejectedValue(new Error("mint failed: 401"));
    const { ctx, request } = fakeCtx();

    const result = await mention(ctx);

    expect(result).toBeNull();
    const [text] = ephemeralTexts(request);
    expect(text).toMatch(/try again/i);
    // Never quote the transport error: it is derived from an endpoint that hands out
    // credentials, and the user can do nothing with a status code.
    expect(text).not.toContain("401");
  });

  // FAILS IF: the bot gate is lost when the fork was rewritten. A dispatched bot is how
  // mention loops start, and it would now dispatch a bot with a MINTED token.
  it("still drops a non-human principal before any lookup", async () => {
    defaultSlackAuth.mockReturnValue({
      principalId: "slack:T012AB3CD:bot:U024BE7LH",
      principalType: "service",
      authenticator: "slack-webhook",
      attributes: { user_id: "U024BE7LH" },
    });

    const result = await mention(fakeCtx().ctx);

    expect(result).toBeNull();
    expect(requestLinkState).not.toHaveBeenCalled();
    expect(requestMintedToken).not.toHaveBeenCalled();
  });

  // FAILS IF: the no-user_id drop is lost. Without a user id there is nowhere to deliver an
  // ephemeral, and dispatching anyway would send the model's answer through handlers that
  // cannot address it privately either.
  it("still drops when there is no user_id to deliver to", async () => {
    vi.spyOn(console, "warn").mockImplementation(() => {});
    defaultSlackAuth.mockReturnValue({ ...humanAuth(), attributes: {} });

    const result = await mention(fakeCtx().ctx);

    expect(result).toBeNull();
    expect(requestMintedToken).not.toHaveBeenCalled();
  });
});

describe("onDirectMessage — the gate that must exist", () => {
  /** The channel config object, so absence-of-key is distinguishable from a null return. */
  async function channelConfig() {
    return (await import("../agent/channels/slack.js")).default as AnyArgs;
  }

  // FAILS IF: `onDirectMessage` is removed from the channel config. eve resolves
  // `onDirectMessage ?? onMessage`, falling back to `defaultOnMessage`, so an ABSENT key is not
  // "DMs are ignored" — it is eve's default, which returns
  // `{auth: defaultSlackAuth(...)}`: an UNCONDITIONAL
  // dispatch with no `decideIdentity`, no `principalType === "user"` gate, no link-state and
  // no mint pre-flight. Asserting the key is defined is the only way to tell the two apart,
  // because both look like "nothing happens" from outside until `message.im` is subscribed.
  it("is supplied explicitly, so eve's unconditional default cannot apply", async () => {
    const channel = await channelConfig();

    expect(channel.onDirectMessage).toBeDefined();
    expect(typeof channel.onDirectMessage).toBe("function");
  });

  // FAILS IF: the handler ever starts dispatching. DMs are out of T4 scope; serving one means
  // wiring the identity pipeline first. A non-null return here would run a model turn under
  // an identity nothing has checked.
  it("drops every DM, dispatching nothing", async () => {
    const channel = await channelConfig();
    const { ctx, request, post } = fakeCtx();

    const result = await channel.onDirectMessage(ctx as AnyArgs, {} as AnyArgs);

    expect(result).toBeNull();
    expect(request).not.toHaveBeenCalled();
    expect(post).not.toHaveBeenCalled();
    expect(requestLinkState).not.toHaveBeenCalled();
    expect(requestMintedToken).not.toHaveBeenCalled();
  });
});

/**
 * eve's REAL edit router, imported by path for the reason `events.test.ts` gives (the package
 * does not export it). Without `onMessageEdited`, eve decides an edit with
 * `defaultOnMessageEdited(config)`, which hands an edit that mentions the bot to
 * `onAppMention` (`docs/channels/slack/reference.mdx`, "Message edits").
 */
const { defaultOnMessageEdited } = await import(
  "../node_modules/eve/dist/src/public/channels/slack/defaults.js"
);

describe("onMessageEdited — an edit repeats no side effect", () => {
  /** An edit of a message that mentions the bot, in a non-DM thread that has a session. */
  function fakeEdit() {
    const message = { text: "<@UBOT> what changed?", ts: "1700000000.000004", raw: {} };
    return { message, previousText: "<@UBOT> what changed", editedTs: "1700000000.000009" };
  }

  // FAILS IF: `onMessageEdited` is removed. eve then routes the edit through `onAppMention`,
  // which asks link-state (a write on the unlinked arm), pre-flights the mint, and either
  // dispatches a second turn or sends the link prompt again. The decider is resolved the way
  // eve's `slackChannel` resolves it (as of eve 1.1.0; recheck on upgrade), so the absent key
  // is tested by its real fallback.
  it("dispatches no turn, asks no link state, mints nothing and sends nothing", async () => {
    const channel = (await import("../agent/channels/slack.js")).default as AnyArgs;
    requestLinkState.mockResolvedValue({ status: "linked", handle: "j-cole-taylor" });
    requestMintedToken.mockResolvedValue({
      status: "token",
      access_token: "at-1",
      expires_at_ms: 1_784_505_600_000,
    });
    const edit = fakeEdit();
    const { ctx, request, post } = fakeCtx();
    const editCtx = { ...ctx, edit, isBotMentioned: () => true };

    const decide = channel.onMessageEdited ?? defaultOnMessageEdited(channel);
    const result = await decide(editCtx as AnyArgs, edit as AnyArgs);

    expect(result).toBeNull();
    expect(requestLinkState).not.toHaveBeenCalled();
    expect(requestMintedToken).not.toHaveBeenCalled();
    expect(request).not.toHaveBeenCalled();
    expect(post).not.toHaveBeenCalled();
  });
});

describe("channel config — rendering and overlap", () => {
  // FAILS IF: the renderer is dropped (every eve default — the answer itself included — would
  // render publicly), or the channel goes back to eve's default `turnPolicy: "steer"`, which folds
  // a second mention in the thread into the RUNNING turn — one that reaches temper as whoever
  // started it.
  it("renders through ephemeralRenderer and queues overlapping turns", async () => {
    const channel = (await import("../agent/channels/slack.js")).default as AnyArgs;
    const { ephemeralRenderer } = await import("../agent/lib/events.js");

    expect(channel.renderers).toEqual([ephemeralRenderer]);
    expect(channel.turnPolicy).toBe("queue");
  });
});

describe("onAppMention — an unrecognized link state", () => {
  // FAILS IF: the link-state fork narrows armlessly — `if (status === "unlinked")` with no
  // arm for anything else — so a drifted status falls through to the mint pre-flight and is
  // treated as `linked`: the one arm that dispatches a turn under a minted token. The
  // `never` binding makes this a compile error too; this test covers the runtime case where
  // a value reaches the fork with the types still passing, which types cannot catch.
  it("does not treat a drifted link status as linked — drops with the generic retry ephemeral and never mints", async () => {
    const error = vi.spyOn(console, "error").mockImplementation(() => {});
    requestLinkState.mockResolvedValue({ status: "quarantined" } as unknown as LinkState);
    const { ctx, request } = fakeCtx();

    const result = await mention(ctx);

    expect(result).toBeNull();
    expect(requestMintedToken).not.toHaveBeenCalled();
    expect(ephemeralTexts(request)).toHaveLength(1);
    expect(ephemeralTexts(request)[0]).toMatch(/try again/i);
    expect(error).toHaveBeenCalled();
  });
});

describe("onAppMention — an unrecognized mint status", () => {
  // FAILS IF: the `default:` arm is dropped from the switch. Without it the switch falls
  // through, `onAppMention` returns `undefined`, and the mention dies with NO ephemeral and
  // NO log — failing closed, but silently and indistinguishably from a lost mention. The
  // `never` binding makes this a compile error too; this test covers the runtime case where
  // the server ships a new status before the agent redeploys, which types cannot catch.
  it("delivers the generic retry ephemeral and logs, instead of silently returning undefined", async () => {
    const error = vi.spyOn(console, "error").mockImplementation(() => {});
    requestLinkState.mockResolvedValue({ status: "linked", handle: "j-cole-taylor" });
    requestMintedToken.mockResolvedValue({ status: "quarantined" } as unknown as MintOutcome);
    const { ctx, request } = fakeCtx();

    const result = await mention(ctx);

    expect(result).toBeNull();
    expect(ephemeralTexts(request)).toHaveLength(1);
    expect(ephemeralTexts(request)[0]).toMatch(/try again/i);
    expect(error).toHaveBeenCalled();
  });

  // FAILS IF: the INNER switch loses its `default:`. The outer one being covered proves
  // nothing about the inner one — a refusal with an unknown `reason` gets past `case
  // "refused"` and then falls out of the nested switch, which is the same silent-undefined
  // death one level down. This is the arm a new Rust `SlackMintRefusal` variant lands in.
  it("also covers an unrecognized refusal REASON, not just an unrecognized status", async () => {
    const error = vi.spyOn(console, "error").mockImplementation(() => {});
    requestLinkState.mockResolvedValue({ status: "linked", handle: "j-cole-taylor" });
    requestMintedToken.mockResolvedValue({
      status: "refused",
      reason: "embargoed",
    } as unknown as MintOutcome);
    const { ctx, request } = fakeCtx();

    const result = await mention(ctx);

    expect(result).toBeNull();
    expect(ephemeralTexts(request)).toHaveLength(1);
    expect(ephemeralTexts(request)[0]).toMatch(/try again/i);
    expect(error).toHaveBeenCalled();
  });
});
