# Tracing a Node process with temper-telemetry-ts

**For integrators.** `@tasker-systems/temper-telemetry-ts` is not an API client. It exports
OpenTelemetry spans from a Node process over OTLP, and reads and writes W3C trace context, the
same way Temper's own Rust services do, so a trace that crosses your process and Temper's stitches
into one. Use it beside [temper-ts](./temper-ts.md) when you want your calls into Temper to appear
in the same trace as Temper's handling of them. The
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
`httpInstrumentations()` instead and hand them to it; they follow the same environment rules and
register nothing. Call `forceFlush()` before a short-lived process exits.

Pass `mcpEndpoint`, the MCP server URL your process connects to, when it runs an MCP client. The
MCP spec has a client probe the endpoint with a `GET` that the server answers `405`; the undici
instrumentation would mark that span an error. With `mcpEndpoint` set, that one response's span
keeps its timing and status code but is not exported as an error.

## Versions

The package version is the npm version, released with every Temper release. It has no generated
code.
