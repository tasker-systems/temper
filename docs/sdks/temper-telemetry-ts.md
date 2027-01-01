# Tracing a Node process with temper-telemetry-ts

**For integrators.** `@tasker-systems/temper-telemetry-ts` is not an API client. It exports
OpenTelemetry spans from a Node process over OTLP, and reads and writes W3C trace context, the
same way Temper's own Rust services do. Use it beside [temper-ts](./temper-ts.md) when you want to
follow a call from your process into Temper's handling of it. Temper never parents its spans on
your trace: once a request's token verifies, Temper's server span records a **link** to the
`traceparent` you sent. Your trace and Temper's are navigable from each other, but they stay two
traces, not one waterfall. An unauthenticated request's trace ids are recorded as fields only. The
[package README](https://github.com/tasker-systems/temper/blob/main/clients/temper-telemetry-ts/README.md) lists its whole public API.

## Install

```bash
npm install @tasker-systems/temper-telemetry-ts
```

An ES module, for Node 22 or later. It depends on the OpenTelemetry JS packages (API, trace SDK,
the OTLP/proto exporter and the undici instrumentation).

## Configure

Unlike the API clients, this package reads the standard OpenTelemetry environment:

| Variable | Effect |
|---|---|
| `OTEL_EXPORTER_OTLP_TRACES_ENDPOINT` | the traces URL, as-is; wins over the general endpoint |
| `OTEL_EXPORTER_OTLP_ENDPOINT` | the collector base; `v1/traces` is appended |
| `OTEL_EXPORTER_OTLP_HEADERS` | headers sent to the collector, typically its credential |
| `OTEL_SERVICE_NAME` | overrides the `serviceName` you pass |
| `OTEL_SDK_DISABLED=true` | turns export off |

With no endpoint set, nothing is exported and every call is a no-op. An endpoint that does not
parse, or is plaintext `http` to anything but `localhost`, `127.0.0.0/8` or `[::1]`, is refused:
export is turned off and the reason logged, never a startup failure, because the collector's
credential and every span would otherwise cross in the clear.

## Use

```typescript
import { initTelemetry, activeTraceparent, forceFlush } from "@tasker-systems/temper-telemetry-ts";

initTelemetry({ serviceName: "my-worker", instrumentHttp: true });
```

`initTelemetry` registers a tracer provider that exports over OTLP/proto. `instrumentHttp`
(off by default) instruments outbound `fetch` through undici; leave it off if you inject trace
context at known call sites yourself with `activeTraceparent()`. `extractContext(headers)` reads
an inbound parent. When a framework owns the tracer provider, take `otlpSpanProcessors()` and
`httpInstrumentations()` instead and hand them to it; neither registers anything.
`otlpSpanProcessors()` follows the environment rules above and is empty when export is off;
`httpInstrumentations()` always returns the undici instrumentation. Call `forceFlush()` before a
short-lived process exits.

Pass `mcpEndpoint`, the MCP server URL your process connects to, when it runs an MCP client. The
MCP client may probe the endpoint with a `GET`, which the server answers `405` as the spec requires
of a server that offers no SSE stream there; the undici instrumentation would mark that span an
error. With `mcpEndpoint` set, that one response's span keeps its timing and status code but is not
exported as an error.

In an [eve](https://eve.dev) agent, call `guardEveLogs()` at the top of
`agent/instrumentation/otel.ts` to keep free text out of eve's `[eve:…]` log records. It
patches the process's console; see [Logging](../concepts/telemetry.md#logging) for what a record then holds.

## Versions

The package version is the npm version, released with every Temper release. It has no generated
code.
