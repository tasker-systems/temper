# Build and Test

Everything runs through cargo-make; Rust tests use cargo-nextest. Both are pinned in `mise.toml`.
`cargo make --list-all-steps` is the full menu.

```bash
cargo make check            # fmt, clippy, docs, machete, drift gates, TS typecheck + biome
cargo make fix              # auto-fix formatting and lint
cargo make test             # unit tests, no database
cargo make docker-up        # start Postgres on 5437 and apply pending migrations
cargo make test-db          # DB integration tests
cargo make test-e2e         # CLI ↔ API ↔ DB (see the test-embed trap in conventions.md)
cargo make test-all         # Rust + TypeScript + integration
cargo make openapi          # regenerate openapi.json and all three SDKs
cargo make generate-ts-types
```

**Generated artifacts:** `openapi`, `generate-ts-types` and `temper skill emit` each restale
committed files that `cargo make check` gates. Read the `generated-artifacts` skill before changing
a response DTO, a route, a ts-rs type, or a shared skill template.

## Narrow runs

```bash
cargo nextest run -p temper-api --features test-db <test_name>
cargo nextest run -p temper-api --features test-db --test <target>
```

Scope to the crate; `--workspace` compiles every crate's tests to run one. Under bare `cargo`,
export `DATABASE_URL=postgresql://temper:temper@localhost:5437/temper_development`.

## Reads on a large account

`large_account_reads_test` asks every read of a generated 50,000-resource account, half of it reached
through sharing, on Postgres 17. *(gated: `test-rust.yml#large-account-reads`)* It asks each read twice,
with the planner expecting different sizes, and each HTTP read and query a third time on reused plans,
since each hides slow plans the others show. A statement may take 2 s and a whole read 4 s; the CI job
allows 5 s and 10 s, through `LARGE_ACCOUNT_STATEMENT_SECONDS` and `LARGE_ACCOUNT_READ_SECONDS`, because
its runner is slower. So a read can pass there and fail here: at 5 s a fast machine misses some of what
2 s catches. A new `GET`, query act or read function that it does not cover fails it, and the message
names the list to add it to. A new parameter that changes what a read costs is not noticed: add it to
`PARAMETERS` in the test. To run it, about three minutes:

```bash
docker run -d --name temper-pg17 -p 127.0.0.1:5617:5432 -e POSTGRES_USER=temper \
  -e POSTGRES_PASSWORD=temper pgvector/pgvector:0.8.2-pg17-trixie
psql postgresql://temper:temper@localhost:5617/template1 \
  -f crates/temper-api/tests/fixtures/pg17_uuidv7.sql
DATABASE_URL=postgresql://temper:temper@localhost:5617/postgres SQLX_OFFLINE=true \
  cargo nextest run -p temper-api --features large-account --test large_account_reads_test
```

Every read's time is then in `target/large-account-reads.md`. When one is over the limit, look first
for work repeated per row: a readability function called from a clause that sees rows, a function
whose body Postgres recomputes for each row that joins it, or `NOT IN (SELECT …)`, or
`x IN (SELECT …)` under an `OR` or a `CASE`, which Postgres hashes only while it expects the set to fit
in memory. A join on `e.source_id = x OR e.target_id = x` compares every row with every edge: list each
edge from both ends and join on one column.

## Things that look like your bug and are not

- **Editing an already-applied migration** fails every DB test with "previously applied but has
  been modified" once the test template holds it: `cargo make test-template`. The template is
  opt-in locally (`TEMPER_TEST_TEMPLATE=true` in `.env`); CI always uses it.
- **`cargo make check` does not run `svelte-check`.** After a shared-type change, run
  `cd packages/temper-ui && bun run check`. A red on `d3-*` types there is a stale `node_modules`
  (`bun install`).
- **Never add a `-E 'binary(...)'` filter to a CI test job** — a filter that makes CI green is
  hiding a test. See `.github/workflows/CLAUDE.md`.
