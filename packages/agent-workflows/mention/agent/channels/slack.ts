import { defaultSlackAuth, slackChannel } from "eve/channels/slack";
import type { SlackContext, SlackMessage } from "eve/channels/slack";

import { deliverEphemeral } from "../lib/ephemeral.js";
import {
  decideIdentity,
  linkVanishedPrompt,
  notVaultedPrompt,
  standingReply,
  unlinkedPrompt,
} from "../lib/identity.js";
import { requestLinkState } from "../lib/link.js";
import { requestMintedToken } from "../lib/mint.js";
import { lookupNames } from "../lib/names.js";
import { ephemeralRenderer } from "../lib/events.js";

/**
 * Slack channel for the @temper mention agent.
 *
 * Route: `POST /eve/v1/slack` (eve's default). HTTP only — no Socket Mode.
 *
 * Credentials are omitted entirely, so eve falls back to `SLACK_BOT_TOKEN` and
 * `SLACK_SIGNING_SECRET` from the environment. That is deliberate for T1: the
 * app is reproducible from the committed `slack-app-manifest.yml` with no
 * feature-flagged Vercel CLI in the loop. Vercel Connect
 * (`connectSlackCredentials`) is the eventual path — see CLAUDE.md.
 */
export default slackChannel({
  /**
   * Every eve default that routes model-derived text to a channel-visible sink
   * — `thread.post` AND the `startTyping` status — is replaced with a
   * channel-root ephemeral or a constant. A dispatched turn runs under the
   * mentioning human's full temper reach, so the answer, every failure message
   * that can quote it, and every reasoning/tool status derived from it belong
   * to that human alone. See `events.ts`, including the documented residual gap
   * on a sign-in's public status line.
   *
   * **The invariant is ONE `thread.post` in this agent, not zero**, and it is
   * `ephemeralFailureNotice` in `lib/ephemeral.ts` — posted only when
   * `chat.postEphemeral` itself failed, carrying only Slack's error code and
   * never the undelivered reply. Silence was the one outcome worth refusing.
   * Any OTHER `thread.post` is a bug.
   */
  renderers: [ephemeralRenderer],

  /**
   * Every active turn finishes before the next mention in the thread starts its own.
   *
   * eve (≥0.33) STEERS by default: a message accepted while a turn is active is folded into that
   * running turn as a correction. In a shared thread that is a cross-user hazard here, because the
   * running turn's tools reach temper as whoever started it — so B's mention would be answered
   * under A's reach. `"queue"` is the pre-0.33 behaviour this agent was built on, and under it
   * messages from different users (different auth contexts) never share a turn
   * (`docs/channels/slack.mdx`, "Control overlapping turns").
   */
  turnPolicy: "queue",

  /**
   * DMs are deliberately NOT served.
   *
   * This is a real gate, not an omission. eve resolves
   * `onDirectMessage ?? onMessage`, falling back to `defaultOnMessage`
   * (`.../slack/slackChannel.js`; re-verified against eve@0.73.0), and the
   * default (`.../slack/defaults.js`) is:
   *
   *   function defaultOnMessage(e,t){return{auth:defaultSlackAuth(t,e)}}
   *
   * — it DISPATCHES UNCONDITIONALLY: no `decideIdentity`, no
   * `principalType === "user"` gate, no link-state, no mint pre-flight. An
   * unlinked human DMing would get a turn that dies into the generic
   * failed-turn line with no path to a link URL, and a bot would get a turn
   * at all. Leaving this key absent means inheriting that.
   *
   * It is currently unreachable — `message.im` is commented out in
   * `slack-app-manifest.yml`'s phase-2 block — but `im:history` is already a
   * live scope, so it is three uncommented lines away.
   *
   * Returning `null` drops. **Enabling `message.im` requires wiring the
   * identity pipeline here first** (the `onAppMention` body, re-grounded: the
   * DM ctx shape and whether a channel-root `chat.postEphemeral` is even
   * meaningful in a DM both need verifying before that body is shared).
   */
  onDirectMessage: async () => null,

  /**
   * Edits are deliberately NOT served.
   *
   * Without this key, eve decides an edit (in a thread that already has a session) with the
   * hook a new message of the same kind reaches — an edit that mentions the bot, before or
   * after the edit, goes to `onAppMention` (`docs/channels/slack/reference.mdx`, "Message
   * edits"). `onAppMention` has side effects on every call: it asks link-state (a write on
   * the unlinked arm), pre-flights the mint, sends an ephemeral on every non-dispatching arm,
   * and dispatches a turn on the linked one. So a user editing their own mention would get a
   * second turn or a second link prompt.
   *
   * eve documents two guards: check `ctx.edit` in each hook, or define this one, which decides
   * every edit in place of `onAppMention`, `onMessage` and `onDirectMessage`. So it also covers
   * the other two if either ever starts dispatching. Returning `null` drops the edit.
   *
   * Edits reach eve only through the `message.*` event subscriptions. The committed
   * `slack-app-manifest.yml` keeps its whole `event_subscriptions` block commented out, so it
   * cannot tell us what the live app subscribes to, and Vercel Connect's defaults include
   * `message.*`. The guard holds however the app is subscribed.
   */
  onMessageEdited: async () => null,

  /**
   * Replaces eve's default mention pipeline (auth derivation + a "Thinking..."
   * typing indicator). We keep the same auth derivation and add the human-only
   * gate, so bots cannot drive a turn.
   *
   * Thrown errors here are caught and logged by eve and the mention is dropped,
   * which is why the best-effort post is wrapped: a Slack hiccup must not
   * silently swallow the mention.
   */
  async onAppMention(ctx: SlackContext, message: SlackMessage) {
    const decision = decideIdentity(defaultSlackAuth(message, ctx));

    // Bots and authorless events never dispatch. Dropping is silent by design:
    // an error reply to a bot is how mention loops start.
    if (decision.kind === "rejected") return null;

    // The link challenge is a CREDENTIAL: whoever opens it binds their temper identity to
    // this Slack principal. So it goes to the mentioning user ONLY — never `thread.post`,
    // which is public. The user id comes from `attributes.user_id`; NEVER from parsing
    // principalId, which has 2-4 segments.
    const userId = decision.auth.attributes.user_id;
    if (typeof userId !== "string") {
      // We cannot postEphemeral without a user id, so this drop is forced — but a silent
      // one leaves the user with nothing and us with no trace. Log the whole principal
      // (never a parse of it) so the drop is at least diagnosable. No `thread.post`
      // fallback: the challenge is a credential and must never go to a public channel.
      console.warn("dropping mention: no user_id on attributes", {
        principalId: decision.principalId,
      });
      return null;
    }

    try {
      // For the page a connect link leads to. Never fails, and never waits long.
      const names = await lookupNames(ctx.slack, userId, decision.auth.attributes.team_id);

      // Ask what to SAY, not for a URL. A linked user gets no challenge and mints no intent;
      // asking for a URL unconditionally is what re-prompted linked users forever.
      const link = await requestLinkState(decision.principalId, names);

      switch (link.status) {
        case "unlinked":
          // Deliver privately, at the CHANNEL ROOT. `deliverEphemeral` owns the why — the
          // `thread_ts`-inheritance trap and the `{ ok, error }` failure surface — and is
          // shared with the event overrides in `events.ts`.
          await deliverEphemeral(ctx, userId, unlinkedPrompt(link.authorize_url));
          // DROP: a turn here would run the model under no identity — no tools, nothing to
          // ground an answer in. The prompt IS the reply.
          return null;

        case "linked":
          // The mint pre-flight below IS the linked arm's work; it stays at this level so
          // the never arm above it reads as the fork it closes.
          break;

        default: {
          // A THIRD link state. Without this arm a drifted status falls past the
          // `"unlinked"` check and is treated as `linked` — the one arm that dispatches a
          // turn under a minted token. The `never` binding makes adding a variant to the
          // Rust response a COMPILE error here, so the runtime arm below should be
          // unreachable: `requestLinkState` validates the body it parses, and this is the
          // backstop for a value that reaches the fork any other way — same argument as
          // the mint `never` below (the wire type is only as honest as the last person
          // who regenerated it).
          const unexpected: never = link;
          console.error("unexpected link state", {
            status: (unexpected as { status?: unknown }).status,
          });
          await deliverEphemeral(
            ctx,
            userId,
            "I couldn't check your temper account just now. Please try again in a moment.",
          );
          return null;
        }
      }

      // PRE-FLIGHT THE MINT, before dispatching. The connection's `getToken` would mint too,
      // but a failure there is a FAILED TURN, and a failed turn is routed to the
      // `turn.settled` handler, which says one deliberately detail-free sentence
      // (`events.ts` — it must not quote model or tool output). That is exactly the generic
      // error each of these three states must NOT collapse into: "you were never vaulted"
      // and "your access was revoked" need different sentences and a remedy, and neither is
      // fixed by trying again. Minting here is what lets us say the true thing.
      //
      // This does mean a successful turn mints TWICE — once here, once inside `getToken`.
      // That is deliberately cheap, not overlooked: the server returns the CACHED access
      // token without touching the refresh token whenever it outlives a 5-minute skew
      // (`slack_grant_vault_service.rs`, `mint_access_token`: "Cached access token still
      // comfortably valid? Hand it back — no refresh, no RT rotation."). So the second mint
      // is a row read, never a second spend of the grant.
      const mint = await requestMintedToken(decision.principalId, names);

      switch (mint.status) {
        case "token":
          // DISPATCH. Returning `auth` is what gives the turn its identity — eve projects
          // this same `principalId` into the connection principal, so the tools run under
          // this human and no one else.
          return { auth: decision.auth };

        case "refused":
          // The refusal's REASON picks the reply, because the reasons carry different
          // remedies and a remedy is the only part of this the user can act on. Re-link
          // fixes `not_vaulted` and nothing else, so only that arm carries a URL; every
          // `standing` refusal needs an admin.
          // Saying "re-link" to a denied human — which the former flat `revoked` arm did —
          // sends them round a loop that cannot terminate.
          switch (mint.reason) {
            case "not_linked":
              await deliverEphemeral(ctx, userId, linkVanishedPrompt(link.handle));
              return null;

            case "not_vaulted":
              // Carries a fresh re-link URL, which is a CREDENTIAL exactly like the unlinked
              // arm's: ephemeral to this user only, never `thread.post`.
              await deliverEphemeral(
                ctx,
                userId,
                notVaultedPrompt(link.handle, mint.authorize_url),
              );
              // DROP: dispatching would fail in `getToken` and overwrite this specific,
              // actionable message with the generic turn-failure line.
              return null;

            case "standing":
              await deliverEphemeral(ctx, userId, standingReply(mint.refusal, link.handle));
              // DROP, for the same reason.
              return null;

            default: {
              // A FOURTH refusal reason — same argument as the outer `never` below.
              const unexpected: never = mint;
              console.error("unexpected mint refusal reason", {
                reason: (unexpected as { reason?: unknown }).reason,
              });
              await deliverEphemeral(
                ctx,
                userId,
                "I couldn't check your temper account just now. Please try again in a moment.",
              );
              return null;
            }
          }

        default: {
          // A THIRD mint status. Without this arm the switch falls through and
          // `onAppMention` returns `undefined` — which eve treats as a drop, so it
          // fails closed, but SILENTLY: no ephemeral, no log, indistinguishable
          // from a mention that never arrived.
          //
          // The `never` binding makes adding a variant to the Rust response a
          // COMPILE error here, so the runtime arm below should be unreachable.
          // It exists because the wire type is only as honest as the last person
          // who regenerated it: a server that ships a new status before this
          // agent redeploys reaches this at runtime with the types still passing.
          const unexpected: never = mint;
          console.error("unexpected mint status", {
            status: (unexpected as { status?: unknown }).status,
          });
          await deliverEphemeral(
            ctx,
            userId,
            "I couldn't check your temper account just now. Please try again in a moment.",
          );
          return null;
        }
      }
    } catch (err) {
      // requestLinkState or requestMintedToken failed (API/network/secret drift). eve
      // swallows a thrown handler, so say something. This is the one genuinely generic
      // reply, and it is generic honestly: we do not know what is wrong, and unlike the
      // three states above, trying again really may work.
      console.error("temper account lookup failed", err);
      await deliverEphemeral(
        ctx,
        userId,
        "I couldn't check your temper account just now. Please try again in a moment.",
      );
      return null;
    }
  },
});
