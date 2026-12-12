import { readFileSync } from "node:fs";

import { describe, expect, it } from "vitest";

import { TEMPER_TS_VERSION } from "../src/index.js";

describe("TEMPER_TS_VERSION", () => {
  // FAILS IF src/version.ts and package.json disagree: the release writer moved one and not the
  // other, or someone edited one by hand.
  it("is package.json's version", () => {
    const manifest = JSON.parse(readFileSync(new URL("../package.json", import.meta.url), "utf8")) as {
      version: string;
    };
    expect(TEMPER_TS_VERSION).toBe(manifest.version);
  });
});
