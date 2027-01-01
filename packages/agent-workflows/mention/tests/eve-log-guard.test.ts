import { readdirSync, readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
import { inspect } from "node:util";

import { EVE_SAFE_LINES } from "@tasker-systems/temper-telemetry-ts";
import { APICallError, createGateway } from "ai";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

/**
 * The log guard against eve's REAL logger and failure report, by deep relative path because eve's export
 * map refuses the specifier. The guard reads the shape of a record eve does not document, so a stand-in
 * would prove nothing: these fail when an upgrade changes that shape.
 */
type Deep = Record<string, (...args: never[]) => unknown>;
const EVE = "../node_modules/eve/dist/src/";
const deep = (path: string) => vi.importActual<Deep>(`${EVE}${path}.js`);

const TEXT = "EXAMPLE TEXT with spaces";
const real = { error: console.error, warn: console.warn, log: console.log };
let printed: unknown[][];

beforeEach(() => {
  printed = [];
  for (const method of ["error", "warn", "log"] as const) {
    console[method] = (...args: unknown[]) => void printed.push(args);
  }
});
afterEach(() => {
  Object.assign(console, real);
  vi.unstubAllEnvs();
});

/** Load the agent's own instrumentation, which is what installs the guard. */
async function guard(): Promise<void> {
  vi.resetModules();
  await import("../agent/instrumentation/otel.js");
}

const refusal = (statusCode: number, body: object) =>
  new APICallError({
    message: TEXT,
    url: "https://provider.invalid",
    requestBodyValues: {},
    statusCode,
    responseBody: JSON.stringify(body),
    data: body,
  });
const ECHO = refusal(400, { error: { message: TEXT, type: "invalid_request_error" }, generationId: "gen_1" });
const UNKNOWN_SHAPE = refusal(400, { unexpected: TEXT });
const OUTAGE = refusal(503, { error: { message: TEXT } });

/** The error the real gateway client raises for this reply, or without a key when `apiKey` is empty. */
const gatewayError = async (apiKey: string, statusCode = 0, type = ""): Promise<Error> => {
  vi.stubEnv("AI_GATEWAY_API_KEY", undefined);
  vi.stubEnv("VERCEL_OIDC_TOKEN", undefined);
  const reply = () => new Response(JSON.stringify({ error: { message: TEXT, type } }), { status: statusCode });
  const model = createGateway({ apiKey, fetch: async () => reply() })("example/model");
  return Promise.resolve(model.doGenerate({ prompt: [] })).then(
    () => Promise.reject(new Error("the call succeeded")),
    (error: Error) => error,
  );
};

/** The step eve reports a failure on, in a session where nothing has happened yet. */
async function step() {
  const { initialSessionProjection } = await deep("protocol/session-projection");
  const session = { sessionId: "wrun_1", history: [] };
  return {
    session: () => session,
    setSession: () => {},
    position: () => ({ turnId: "turn_0" }),
    view: () => ({ projection: initialSessionProjection!(), turn: { batches: [] } }),
    apply: async () => {},
  };
}

/** eve's report of one failed model call, returning what eve decided the turn's outcome is. */
async function reportFailure(error: Error): Promise<unknown> {
  await deep("runtime/register-eve-host"); // registers the rules that name a known failure
  const { reportModelCallFailure } = await deep("execution/model-port/call/failure");
  const { eveModelErrorsPort } = await deep("execution/model-port/call/gateway-errors");
  const harness = { emit: () => {}, hostPorts: { provider: { modelErrors: eveModelErrorsPort } } };
  const state = await step();
  const { outcome } = (await reportModelCallFailure!(harness as never, state as never, error as never, {} as never)) as {
    outcome: unknown;
  };
  return outcome;
}

describe("the log guard on eve's own records", () => {
  // The control: without it, a pass below could mean the record never held the text, or was never written.
  it.each([["a refusal", ECHO], ["an unknown body", UNKNOWN_SHAPE], ["an outage", OUTAGE]])(
    "control: the record for %s without the guard",
    async (_what, error) => {
      await reportFailure(error);
      expect(printed).toHaveLength(1);
      expect(inspect(printed, { depth: null })).toContain(TEXT);
    },
  );

  it("keeps what identifies a refusal, and none of its text", async () => {
    await guard();
    await reportFailure(ECHO);
    expect(printed).toEqual([
      [
        "[eve:harness.tool-loop] [line withheld]",
        {
          errorId: expect.any(String),
          sessionId: "wrun_1",
          turnId: "turn_0",
          details: {
            statusCode: 400,
            upstreamStatusCode: 400,
            upstreamType: "invalid_request_error",
            generationId: "gen_1",
            withheld: 3,
          },
        },
      ],
    ]);
  });

  it.each([
    ["a missing key", () => gatewayError(""), "AI Gateway authentication failed: AI Gateway received no credentials."],
    [
      "a rejected key",
      () => gatewayError("fake", 401, "authentication_error"),
      "AI Gateway authentication failed: AI Gateway rejected the provided API key.",
    ],
    [
      "an unknown model",
      () => gatewayError("fake", 404, "model_not_found"),
      "Model not found: The requested model is not available.",
    ],
  ])("names the cause for %s", async (_what, fail, line) => {
    const error = await fail();
    await guard();
    await reportFailure(error);
    expect(printed).toEqual([
      [`[eve:harness.tool-loop] ${line}`, { errorId: expect.any(String), sessionId: "wrun_1", turnId: "turn_0", withheld: 1 }],
    ]);
  });

  it.each([["an unknown body", UNKNOWN_SHAPE], ["an outage", OUTAGE]])("prints no text for %s", async (_what, error) => {
    await guard();
    await reportFailure(error);
    expect(printed).toHaveLength(1);
    expect(printed[0]?.[1]).toMatchObject({ sessionId: "wrun_1", turnId: "turn_0" });
    expect(inspect(printed, { depth: null })).not.toContain(TEXT);
  });

  it("prints no text for a failed compaction or a failed tool", async () => {
    await guard();
    const { reportCompactionFailure } = await deep("execution/model-port/call/failure");
    const { createLogger, logError } = await deep("context/logging");
    await reportCompactionFailure!((await step()) as never, new Error(TEXT) as never);
    logError!(createLogger!("harness.tool-loop" as never) as never, "tool execution failed" as never, new TypeError(TEXT) as never, {
      toolName: "temper__search",
      toolCallId: "call_1",
    } as never);
    expect(printed).toEqual([
      ["[eve:harness.tool-loop] [line withheld]", { sessionId: "wrun_1", turnId: "turn_0" }],
      [
        "[eve:harness.tool-loop] tool execution failed",
        {
          toolName: "temper__search",
          toolCallId: "call_1",
          error: { errorId: expect.any(String), name: "TypeError", withheld: 2 },
        },
      ],
    ]);
  });

  it("does not change what eve decides about a failure", async () => {
    const decide = async () => {
      const { classifyModelCallError } = await deep("execution/model-port/call/errors");
      const failures = [ECHO, UNKNOWN_SHAPE, OUTAGE];
      return [
        failures.map((error) => classifyModelCallError!(error as never)),
        await Promise.all(failures.map(reportFailure)),
      ];
    };
    const before = await decide();
    await guard();
    expect(await decide()).toEqual(before);
  });

  // FAILS IF: an upgrade rewords a line. It would still be safe, but printed as withheld.
  it("lists only lines eve still contains", () => {
    const root = fileURLToPath(new URL(EVE, import.meta.url));
    const source = readdirSync(root, { recursive: true, encoding: "utf8" })
      .filter((path) => path.endsWith(".js"))
      .map((path) => readFileSync(`${root}${path}`, "utf8"))
      .join("\n");
    // eve joins a known failure's name and message with ": " as it logs them.
    const missing = (line: string) => !line.split(": ").every((part) => source.includes(part));
    expect([...EVE_SAFE_LINES].filter(missing)).toEqual([]);
  });

  it("is off under eve dev, by the variable eve itself sets", async () => {
    const { EVE_DEV_ENV_FLAG } = (await deep("internal/application/dev-environment")) as unknown as { EVE_DEV_ENV_FLAG: string };
    vi.stubEnv(EVE_DEV_ENV_FLAG, "1");
    await guard();
    await reportFailure(ECHO);
    expect(inspect(printed, { depth: null })).toContain(TEXT);
  });
});
