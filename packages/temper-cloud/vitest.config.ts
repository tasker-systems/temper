import { defineConfig } from "vitest/config";

export default defineConfig({
  test: {
    include: ["tests/**/*.test.ts"],
    exclude: ["tests/integration/**"],
    // Reset with the modules under test: it holds one tracer provider for its lifetime, and a test
    // stands for one function instance.
    server: { deps: { inline: [/temper-telemetry-ts/] } },
  },
});
