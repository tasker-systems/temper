import { createServer, type Server } from "node:http";
import type { AddressInfo } from "node:net";

import { context, metrics, propagation, trace } from "@opentelemetry/api";
import { afterAll, afterEach, beforeAll, beforeEach, describe, expect, it, vi } from "vitest";

/**
 * eve's REAL startup path, by deep relative path because eve's export map refuses the specifier. It
 * goes one step past `otlp-off.test.ts`: collecting the pipeline succeeds with the switch on, and it
 * is registering it that throws.
 */
type Providers = {
  seedInstrumentationProviders: () => void;
  registerInstrumentationProvider: (slot: { agentName: string; slot: string; value: unknown }) => Promise<void>;
  finalizeInstrumentationProviders: (options: { serviceName: string }) => Promise<unknown>;
  shutdownInstrumentationProviders: () => Promise<void>;
};

const AGENT = "mention";

/** Start instrumentation as a built server does: eve's own defaults, then each file in its slot. */
async function start(): Promise<Providers> {
  vi.resetModules();
  // @ts-expect-error eve ships no types for this module.
  const eve = (await import("../node_modules/eve/dist/src/instrumentation/providers.js")) as Providers;
  const slots = {
    otel: (await import("../agent/instrumentation/otel.js")).default,
    otlp: (await import("../agent/instrumentation/otlp.js")).default,
  };
  eve.seedInstrumentationProviders();
  for (const [slot, value] of Object.entries(slots)) {
    await eve.registerInstrumentationProvider({ agentName: AGENT, slot, value });
  }
  await eve.finalizeInstrumentationProviders({ serviceName: AGENT });
  return eve;
}

/** Whether a real tracer is registered: the API's no-op one hands out spans that do not record. */
function traces(): boolean {
  const span = trace.getTracer("test").startSpan("probe");
  const recording = span.isRecording();
  span.end();
  return recording;
}

/** eve and OpenTelemetry both keep one registration per process; each case needs a fresh one. */
function forgetRegistrations(): void {
  const process = globalThis as { __eve_globals__?: Map<string, unknown>; [runtime: symbol]: unknown };
  process.__eve_globals__?.delete("eve.harness-instrumentation-providers");
  delete process[Symbol.for("eve.instrumentation-runtime")];
  for (const api of [trace, context, propagation, metrics]) api.disable();
}

/** An OTLP collector on this machine that only counts what it is sent. */
let collector: Server;
let collectorUrl: string;
let received = 0;
beforeAll(async () => {
  collector = createServer((request, response) => {
    received += 1;
    request.resume();
    response.end("{}");
  });
  await new Promise<void>((resolve) => collector.listen(0, "127.0.0.1", resolve));
  collectorUrl = `http://127.0.0.1:${(collector.address() as AddressInfo).port}`;
});
afterAll(() => collector.close());

describe.each(["none", "production"])("startup with VERCEL_ENV %s", (vercelEnv) => {
  let eve: Providers | undefined;

  beforeEach(() => {
    forgetRegistrations();
    // eve adds Vercel Agent Runs by itself on preview and production.
    vi.stubEnv("VERCEL_ENV", vercelEnv === "none" ? undefined : vercelEnv);
    vi.stubEnv("OTEL_SDK_DISABLED", undefined);
    vi.stubEnv("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT", undefined);
    vi.stubEnv("OTEL_EXPORTER_OTLP_ENDPOINT", collectorUrl);
  });
  afterEach(async () => {
    await eve?.shutdownInstrumentationProviders();
    eve = undefined;
    forgetRegistrations();
    vi.unstubAllEnvs();
  });

  it("registers a tracer when the switch is unset", async () => {
    eve = await start();
    expect(traces()).toBe(true);
  });

  // FAILS IF: otel.ts stops removing the variable. eve reads any value as disabled, registers no tracer,
  // then throws "another runtime already owns the global tracer provider" and the agent never starts.
  it.each(["true", " TRUE ", "false", "1"])("registers a tracer when OTEL_SDK_DISABLED is %j", async (value) => {
    vi.stubEnv("OTEL_SDK_DISABLED", value);
    eve = await start();
    expect(traces()).toBe(true);
  });
});

/** The parts of eve that turn the trace policy into what a model call and a stored session carry. */
type Deep = Record<string, (...args: never[]) => unknown>;
const deep = (path: string) => vi.importActual<Deep>(`../node_modules/eve/dist/src/${path}.js`);

/** What eve decides for one session with a public Slack channel, asked of eve's own functions. */
async function publicSession(): Promise<{ retention: unknown; transcripts: unknown; visible: unknown }> {
  const { prepareInitialEntry } = await deep("execution/initial-entry");
  const { buildRunContext } = await deep("execution/runtime-context");
  const { bindSessionInstrumentation, initializeSessionInstrumentation } = await deep("instrumentation/runtime");
  const { resolveCallProviderOptions } = await deep("execution/model-port/provider-safety");
  const { buildSessionAttributes } = await deep("execution/eve-workflow-attributes");

  const agent = { id: AGENT, reference: { kind: "runtime" }, settings: {} };
  const adapter = { kind: "slack", instrumentation: { audience: () => "public" } };
  const run = { adapter, auth: null, input: { message: "hi" } };
  const prepared = (await prepareInitialEntry!({ agent } as never, run as never, undefined as never)) as {
    entry: { retention?: number };
    serializedContext: unknown;
  };
  const attributes = buildSessionAttributes!({ serializedContext: prepared.serializedContext } as never) as Record<
    string,
    unknown
  >;

  const ctx = buildRunContext!({ agent, run } as never);
  initializeSessionInstrumentation!({ agentName: AGENT, ctx } as never);
  const session = { sessionId: "s1", state: {} };
  const bound = bindSessionInstrumentation!({ agentName: AGENT, ctx, rootSessionId: "s1", sessionId: "s1" } as never) as {
    prepareExecution: () => { runStep: (step: unknown, call: (i: unknown) => unknown) => Promise<unknown> };
  };
  const options = (await bound
    .prepareExecution()
    .runStep({ session, hasInput: false }, (instrumentation) =>
      resolveCallProviderOptions!({
        ctx,
        auth: null,
        profile: { gateway: true, provider: "anthropic" },
        session,
        suppressGatewayTranscripts: (instrumentation as { suppressGatewayTranscripts: unknown }).suppressGatewayTranscripts,
      } as never),
    )) as { gateway?: { transcripts?: unknown } };

  return {
    retention: prepared.entry.retention,
    transcripts: options.gateway?.transcripts,
    visible: attributes["$eve.is_trace_content_visible"],
  };
}

describe("OTEL_SDK_DISABLED=true on Vercel production", () => {
  let eve: Providers | undefined;

  beforeEach(() => {
    forgetRegistrations();
    received = 0;
    vi.stubEnv("VERCEL_ENV", "production");
    vi.stubEnv("OTEL_SDK_DISABLED", undefined);
  });
  afterEach(async () => {
    await eve?.shutdownInstrumentationProviders();
    eve = undefined;
    forgetRegistrations();
    vi.unstubAllEnvs();
  });

  /** Requests the collector received for one span, once eve has flushed. */
  async function exported(variable: string, path: string): Promise<number> {
    vi.stubEnv("OTEL_EXPORTER_OTLP_ENDPOINT", undefined);
    vi.stubEnv("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT", undefined);
    vi.stubEnv(variable, `${collectorUrl}${path}`);
    eve = await start();
    expect(traces()).toBe(true);
    const { getInstrumentationRuntime } = await deep("instrumentation/runtime-global");
    await (getInstrumentationRuntime!() as { forceFlush: () => Promise<void> }).forceFlush();
    await eve.shutdownInstrumentationProviders();
    eve = undefined;
    return received;
  }

  // FAILS IF: otel.ts keeps either endpoint variable when the switch is on. The unset half shows that
  // the same span does arrive otherwise.
  it.each([
    ["OTEL_EXPORTER_OTLP_ENDPOINT", ""],
    ["OTEL_EXPORTER_OTLP_TRACES_ENDPOINT", "/v1/traces"],
  ])("exports nothing to %s", async (variable, path) => {
    expect(await exported(variable, path)).toBeGreaterThan(0);
    forgetRegistrations();
    received = 0;
    vi.stubEnv("OTEL_SDK_DISABLED", "true");
    expect(await exported(variable, path)).toBe(0);
  });

  // FAILS IF: the switch turns `otel()` off, or its `tracePolicy` goes. eve's own default allows content
  // for a public audience, so it would drop all three.
  it.each([undefined, "true"])("keeps the content rule for a public Slack channel when the switch is %j", async (value) => {
    vi.stubEnv("OTEL_SDK_DISABLED", value);
    eve = await start();
    expect(await publicSession()).toEqual({ retention: 0, transcripts: false, visible: false });
  });
});
