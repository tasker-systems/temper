import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

/**
 * eve's REAL pipeline collector. A deep relative path into `node_modules`, because eve's export map
 * refuses the specifier: what is under test is how eve reads our declaration, so a stand-in would
 * prove nothing. eve's typings leave the function out, so its shape is stated here.
 */
const { collectOtelPipeline } = (await import(
  "../node_modules/eve/dist/src/instrumentation/tracing/eve/otel-declaration.js"
)) as unknown as {
  collectOtelPipeline: (declared: readonly unknown[]) => {
    configuration: { spanProcessors?: readonly unknown[] };
  };
};

/** The span processors eve would run with, for `agent/instrumentation/otlp.ts` loaded under this env. */
async function processors(): Promise<readonly unknown[]> {
  vi.resetModules();
  const { default: otlp } = await import("../agent/instrumentation/otlp.js");
  return collectOtelPipeline([otlp]).configuration.spanProcessors ?? [];
}

/**
 * eve reads an integration that declares nothing as "not configured", and then builds its own exporter
 * from `OTEL_EXPORTER_OTLP_*`. Our empty list means "do not export", so eve must not fill it in.
 */
describe("trace export that is off stays off", () => {
  beforeEach(() => {
    vi.stubEnv("OTEL_SDK_DISABLED", undefined);
    vi.stubEnv("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT", undefined);
    vi.stubEnv("OTEL_EXPORTER_OTLP_ENDPOINT", "https://otlp.example.com");
    vi.stubEnv("OTEL_EXPORTER_OTLP_HEADERS", "authorization=Bearer t0ken");
  });
  afterEach(() => {
    vi.unstubAllEnvs();
  });

  // Guards the two below: this env does export, so their zero is the switch and not a missing setting.
  it("exports to an https endpoint", async () => {
    expect(await processors()).not.toHaveLength(0);
  });

  // FAILS IF: otlp.ts stops declaring `runtimeContext`, which is what tells eve it is configured.
  it("has no processor when OTEL_SDK_DISABLED is true", async () => {
    vi.stubEnv("OTEL_SDK_DISABLED", "true");
    expect(await processors()).toHaveLength(0);
  });

  it("has no processor for a plaintext endpoint off this machine", async () => {
    vi.stubEnv("OTEL_EXPORTER_OTLP_ENDPOINT", "http://otlp.example.com");
    expect(await processors()).toHaveLength(0);
  });
});
