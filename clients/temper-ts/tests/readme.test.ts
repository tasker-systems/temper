import { readFileSync } from "node:fs";
import { describe, expect, it } from "vitest";

/**
 * The README is what npm renders, and its Usage snippet is what an integrator copies. These pin the
 * variable names it teaches against the headless credential contract: the four `TEMPER_M2M_*`
 * variables, and never the `TEMPER_CLIENT_*` spellings no Temper surface reads. The negative
 * assertions are the load-bearing ones; a presence-only check stays green beside a stale name.
 */
const readme = readFileSync(new URL("../README.md", import.meta.url), "utf8");

describe("README", () => {
  it.each(["TEMPER_M2M_TOKEN_URL", "TEMPER_M2M_CLIENT_ID", "TEMPER_M2M_CLIENT_SECRET", "TEMPER_M2M_AUDIENCE"])(
    "names %s",
    (name) => {
      expect(readme).toContain(name);
    },
  );

  it.each(["TEMPER_CLIENT_ID", "TEMPER_CLIENT_SECRET"])("never names %s, which nothing reads", (name) => {
    expect(readme).not.toContain(name);
  });

  it("names credentialsFromEnv as the opt-in reader", () => {
    expect(readme).toContain("credentialsFromEnv");
  });
});
