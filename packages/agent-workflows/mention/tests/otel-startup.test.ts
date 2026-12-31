import { context, metrics, propagation, trace } from "@opentelemetry/api";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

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
    "agent-runs": (await import("../agent/instrumentation/agent-runs.js")).default,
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
  delete (globalThis as { __eve_globals__?: unknown }).__eve_globals__;
  for (const api of [trace, context, propagation, metrics]) api.disable();
}

describe.each(["none", "production"])("startup with VERCEL_ENV %s", (vercelEnv) => {
  let eve: Providers | undefined;

  beforeEach(() => {
    forgetRegistrations();
    // eve adds Vercel Agent Runs by itself on preview and production.
    vi.stubEnv("VERCEL_ENV", vercelEnv === "none" ? undefined : vercelEnv);
    vi.stubEnv("OTEL_SDK_DISABLED", undefined);
    vi.stubEnv("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT", undefined);
    vi.stubEnv("OTEL_EXPORTER_OTLP_ENDPOINT", "http://127.0.0.1:9");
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

  // FAILS IF: any file under agent/instrumentation/ stays on with the switch on. eve then throws
  // "another runtime already owns the global tracer provider" and the agent never starts.
  it.each(["true", " TRUE "])("starts, with no tracer, when OTEL_SDK_DISABLED is %j", async (value) => {
    vi.stubEnv("OTEL_SDK_DISABLED", value);
    eve = await start();
    expect(traces()).toBe(false);
  });

  // FAILS IF: otel.ts stops removing a value that is not our "disabled"; eve reads any value as disabled.
  it.each(["false", "1"])("registers a tracer when OTEL_SDK_DISABLED is %j", async (value) => {
    vi.stubEnv("OTEL_SDK_DISABLED", value);
    eve = await start();
    expect(traces()).toBe(true);
  });
});
