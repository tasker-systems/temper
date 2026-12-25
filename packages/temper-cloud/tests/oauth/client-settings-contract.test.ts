/**
 * The TypeScript half of tests/contracts/as-client-settings.json. The Rust half is
 * `temper admin oidc render-env`'s own parsers (crates/temper-cli/src/oidc_settings/); both read
 * the same cases, so the renderer cannot pass a value the authorization server refuses.
 */
import { readFileSync } from "node:fs";
import { describe, expect, it } from "vitest";
import { type ClientLifetimes, parseClientLifetimes } from "../../src/oauth/lifetimes.js";
import { parsePostLogoutRedirects } from "../../src/oauth/post-logout.js";

interface ContractCase {
  name: string;
  raw: string | null;
  registered?: string[];
  accept?: Record<string, unknown>;
  refuse?: { mentions: string[]; never_mentions?: string[] };
}

interface Contract {
  registered: string[];
  AS_CLIENT_LIFETIMES: ContractCase[];
  AS_POST_LOGOUT_REDIRECTS: ContractCase[];
}

const contract: Contract = JSON.parse(
  readFileSync(
    new URL("../../../../tests/contracts/as-client-settings.json", import.meta.url),
    "utf8",
  ),
);

const WIRE_FIELDS: Readonly<Record<keyof ClientLifetimes, string>> = {
  accessTtlSeconds: "access_ttl_seconds",
  refreshTtlSeconds: "refresh_ttl_seconds",
  refreshChainMaxSeconds: "refresh_chain_max_seconds",
};

/** The parsed lifetimes back in the variable's own wire shape, as the contract states them. */
function lifetimesToWire(parsed: ReturnType<typeof parseClientLifetimes>) {
  const out: Record<string, Record<string, number>> = {};
  for (const [clientId, lifetimes] of Object.entries(parsed)) {
    const entry: Record<string, number> = {};
    for (const [field, value] of Object.entries(lifetimes)) {
      entry[WIRE_FIELDS[field as keyof ClientLifetimes]] = value as number;
    }
    // defineProperty: a `__proto__` key must stay an ordinary own key here too.
    Object.defineProperty(out, clientId, { value: entry, enumerable: true });
  }
  return out;
}

function runCases(
  cases: ContractCase[],
  parse: (raw: string | undefined, registered: readonly string[]) => Record<string, unknown>,
) {
  it.each(cases.map((c) => [c.name, c] as const))("%s", (_name, c) => {
    const raw = c.raw ?? undefined;
    const registered = c.registered ?? contract.registered;
    if (c.accept !== undefined) {
      expect(parse(raw, registered)).toEqual(c.accept);
      return;
    }
    expect(c.refuse, "a case states accept or refuse").toBeDefined();
    let message = "";
    try {
      parse(raw, registered);
    } catch (err) {
      message = (err as Error).message;
    }
    expect(message, "the value must be refused").not.toBe("");
    for (const mention of c.refuse?.mentions ?? []) {
      expect(message).toContain(mention);
    }
    for (const absent of c.refuse?.never_mentions ?? []) {
      expect(message).not.toContain(absent);
    }
  });
}

describe("AS_CLIENT_LIFETIMES contract", () => {
  it("has cases", () => expect(contract.AS_CLIENT_LIFETIMES.length).toBeGreaterThan(0));
  runCases(contract.AS_CLIENT_LIFETIMES, (raw, registered) =>
    lifetimesToWire(parseClientLifetimes(raw, registered)),
  );
});

describe("AS_POST_LOGOUT_REDIRECTS contract", () => {
  it("has cases", () => expect(contract.AS_POST_LOGOUT_REDIRECTS.length).toBeGreaterThan(0));
  runCases(contract.AS_POST_LOGOUT_REDIRECTS, (raw, registered) => ({
    ...parsePostLogoutRedirects(raw, registered),
  }));
});
