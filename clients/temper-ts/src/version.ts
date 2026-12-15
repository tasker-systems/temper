/**
 * This package's version: the same string as `package.json`'s `version`.
 *
 * `tools/scripts/release/update-versions.sh --ts` writes it in the bump that writes
 * `package.json`, and `tests/version.test.ts` fails when the two differ. It is a literal rather
 * than a read of `package.json` at run time because consumers bundle this package, and a read of a
 * file beside the module is exactly what a bundle can drop.
 *
 * This file stands alone (no imports), as the gem's `version.rb` and temper-py's `version.py` do,
 * so the release writer's one-line rewrite is the whole edit.
 */
export const TEMPER_TS_VERSION = "0.6.6";
