import { readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
import { afterEach, expect, it } from "vitest";
import { Ambient, ClientCredentials, createTemperClient } from "../src/index.js";
import { type MockApi, type MockIssuer, startMockApi, startMockIssuer } from "../src/testing/index.js";

// The client half of the cross-language wire contract in tests/contracts/m2m-token-request.json.
// The gem's spec asserts IT emits this shape; the AS's integration test asserts the server ACCEPTS
// it. Neither catches a mismatch alone — which is exactly how the gem shipped a JSON mint against a
// formData() parser with both suites green.
const contract = JSON.parse(
  readFileSync(fileURLToPath(new URL("../../../tests/contracts/m2m-token-request.json", import.meta.url)), "utf8"),
) as {
  content_type: string;
  required_params: string[];
  grant_type: string;
};

let issuer: MockIssuer | undefined;
let api: MockApi | undefined;

afterEach(async () => {
  await issuer?.close();
  await api?.close();
  issuer = undefined;
  api = undefined;
});

it("emits exactly the content type and params the shared wire contract requires", async () => {
  issuer = await startMockIssuer({ flavor: "temper-as", clientId: "tmpr_c", clientSecret: "s3cr3t" });
  const creds = new ClientCredentials({
    tokenUrl: issuer.url,
    clientId: "tmpr_c",
    clientSecret: "s3cr3t",
  });

  await creds.token();

  const sent = issuer.requests[0];
  expect(sent?.contentType).toBe(contract.content_type);
  expect(Object.keys(sent?.params ?? {})).toEqual(expect.arrayContaining(contract.required_params));
  expect(sent?.params.grant_type).toBe(contract.grant_type);
});

// The client half of tests/contracts/ambient-request.json, which temper-py and temper-rb pin too.
const ambientContract = JSON.parse(
  readFileSync(fileURLToPath(new URL("../../../tests/contracts/ambient-request.json", import.meta.url)), "utf8"),
) as {
  absent_request_headers: string[];
  required_request_headers: Record<string, string>;
  on_401: { requests_sent: number };
};

it("sends an ambient request the shared contract describes, and stops at its 401", async () => {
  api = await startMockApi({ rejectFirst: 1 });
  const seen: Headers[] = [];
  const client = createTemperClient({
    baseUrl: new URL(api.url).origin,
    credentials: new Ambient(),
    fetch: (input) => {
      seen.push(new Headers(input.headers));
      return fetch(input);
    },
  });

  const { response } = await client.GET("/api/profile");

  expect(response.status).toBe(401);
  expect(seen).toHaveLength(ambientContract.on_401.requests_sent);
  for (const name of ambientContract.absent_request_headers) {
    expect(seen[0]?.has(name)).toBe(false);
  }
  for (const [name, value] of Object.entries(ambientContract.required_request_headers)) {
    expect(seen[0]?.get(name)).toBe(value);
  }
});
