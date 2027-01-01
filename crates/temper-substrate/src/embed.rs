use anyhow::Result;
use sqlx::{PgPool, Row};
use uuid::Uuid;

/// Job A (spec §1 "Job A — embed", §6a): embed every current, non-folded chunk's authored content
/// and write the 768-dim vector back to `kb_chunks.embedding` (the column the seed leaves empty —
/// spec line 249). Content lives in `kb_chunk_content` keyed by chunk, per the content-block
/// primitive (`kb_content_blocks → kb_chunks → kb_chunk_content`); the chunks already exist in the
/// seed, so this fills their embeddings rather than creating rows. Cosine never enters formation —
/// these embeddings feed only the downstream SQL readouts (content_cohesion, telos_alignment, …).
pub async fn embed_chunks(pool: &PgPool) -> Result<()> {
    // Embed only chunks that lack an embedding — embeddings are deterministic for unchanged content, so
    // re-runs (run_eval invokes the binary several times) skip already-embedded chunks instead of paying
    // the full ONNX cost again. (Content-mutation re-embed is a content_hash check — deferred to the
    // scenario-DSL work; this eval's content is immutable once seeded.)
    let chunks = sqlx::query!(
        "SELECT ch.id AS chunk_id, cc.content \
         FROM kb_chunks ch \
         JOIN kb_chunk_content cc ON cc.chunk_id = ch.id \
         JOIN kb_content_blocks b ON b.id = ch.block_id \
         WHERE ch.is_current AND NOT b.is_folded AND ch.embedding IS NULL",
    )
    .fetch_all(pool)
    .await?;
    for row in chunks {
        let chunk_id = row.chunk_id;
        let content = row.content;
        if content.trim().is_empty() {
            continue;
        }
        // submodule call path (no re-exports in temper-ingest lib.rs); bge-768, l2-normalized.
        let embeddings = temper_ingest::embed::embed_texts(&[content.as_str()])?;
        let emb = &embeddings[0];
        let vec_lit = format!(
            "[{}]",
            emb.iter()
                .map(|f| f.to_string())
                .collect::<Vec<_>>()
                .join(",")
        );
        // The write guards of `CHUNK_EMBEDDING_WRITE_BACK`: currency and erasure, re-checked at
        // write time.
        sqlx::query(
            "UPDATE kb_chunks SET embedding = $1::vector WHERE id = $2 \
             AND kb_chunks.is_current \
             AND EXISTS (SELECT 1 FROM kb_content_blocks b \
                          WHERE b.id = kb_chunks.block_id AND NOT b.is_folded \
                          FOR KEY SHARE) \
             AND EXISTS (SELECT 1 FROM kb_resources r \
                          WHERE r.id = kb_chunks.resource_id AND r.erased_at IS NULL \
                          FOR KEY SHARE)",
        )
        .bind(vec_lit)
        .bind(chunk_id)
        .execute(pool)
        .await?;
    }
    Ok(())
}

/// The erased-chunk exclusion, ONCE (D4 arm 2; re-keyed to the ROW by the offboarding
/// ruling, 20260911000000 — decision 01a08dc2: the hash is the record key, never the
/// reach). A chunk is excluded from embed work when IT is the wiped row: its own content
/// is empty AND its hash is in `kb_erased_content`. The erasure nulled its vector and
/// provenance together, and the chunk must stop being stale work or the wedge this file's
/// no-disjunct warning describes returns with the polarity flipped: the chunk would stay
/// stale forever, `remaining` would never reach zero, and the resource would be
/// re-enqueued every minute embedding nothing. As a predicate exclusion the wiped chunk
/// stops being stale, the resource converges with the vector NULL, and
/// `count_stale_chunks` — which MUST select exactly what [`STALE_CHUNK_PREDICATE`]
/// selects — stays in lockstep for free.
///
/// The row anchor is what the ruling adds. The 2026-08-31 spelling excluded by hash
/// membership alone — "emptiness must not be the gate; the set is" — which excluded
/// another principal's live, identical-prose chunk from embed work forever: an erasure
/// elsewhere made this chunk unsearchable. Only the wiped row's own emptiness, joined to
/// the set, excludes; a same-hash chunk with intact content embeds normally.
///
/// This const is the single spelling every consumer interpolates: [`STALE_CHUNK_PREDICATE`]
/// below (pinned to it by `stale_chunk_predicate_carries_the_erased_hash_exclusion`), and the
/// two "is there work?" queries in temper-services' `embed_service` (`enqueue_stale` /
/// `stale_summary`), which build their SQL by `format!` for exactly this reason — a shared
/// SQL clause cannot be interpolated into a compile-time-checked `query!` macro. The pin test
/// is what keeps this const's copies honest; four sites moving together was the old contract,
/// and four sites moved apart before it.
pub const ERASED_HASH_EXCLUSION: &str = "NOT EXISTS ( \
         SELECT 1 FROM kb_erased_content ec \
          JOIN kb_chunk_content cc ON cc.chunk_id = ch.id \
           AND cc.content = '' \
          WHERE ec.content_hash = ch.content_hash)";

/// A chunk is **stale** when its vector was not produced by the model this build embeds with.
///
/// One clause, and it subsumes both jobs that used to need two mechanisms:
///
/// - the original async-embed backfill (a deferred chunk has BOTH `embedding` and `embedded_with`
///   NULL, and `NULL IS DISTINCT FROM <sha>` is TRUE — so it is still caught), and
/// - **re-embedding after a model change**, which previously had no mechanism at all.
///
/// It is why the re-embed needs no backfill script: rows written before `embedded_with` existed carry
/// NULL, so they are stale *by definition* the moment the column ships — and any future model change
/// re-stales the index automatically. Marking dirty is a `NULL`, not a data migration.
///
/// **There is deliberately NO `embedding IS NULL OR` disjunct**, and that is load-bearing. With it, a
/// chunk whose content is blank — nothing to embed, so it is stamped with the current model and left
/// with a NULL vector — would stay stale FOREVER: `remaining` would never reach zero, the drain would
/// re-enqueue that resource every single minute in perpetuity embedding nothing, and `stale_summary`
/// would never converge, destroying the operator's only progress signal. The disjunct is redundant
/// (see the deferred-chunk case above) and it is a wedge. `_insert_chunk` keeps the two columns
/// coherent (no vector ⇒ no provenance), so this clause alone is complete for every row the projector
/// writes.
///
/// Scoping by `is_current` is what makes create-then-update supersede naturally: a body revise makes
/// the new generation current and the old non-current, so a job — whenever it runs — only ever embeds
/// the resource's *live* chunks.
///
/// The erased-content exclusion near the end is [`ERASED_HASH_EXCLUSION`], interpolated by
/// consumers and pinned here by test; see that const for why exclusion, not loop-skip.
///
/// The last clause excludes every chunk of an **erased resource** (`erased_at IS NOT NULL`, spec
/// 2026-09-28 D13) — the same exclusion-not-skip reasoning. The resource-erasure act empties the
/// chunks and nulls `embedded_with` but enters no hash in `kb_erased_content`, and the drain's
/// write-backs refuse an erased resource ([`CHUNK_EMBEDDING_WRITE_BACK`] and
/// [`stamp_blank_chunks`]).
/// Without this clause those chunks would stay stale and unstampable forever: a job in flight
/// across the act would report `remaining > 0` and re-enqueue every tick. With it, the husk's
/// chunks are not work, and that job reports `remaining = 0` and completes.
pub const STALE_CHUNK_PREDICATE: &str = "ch.is_current \
     AND NOT b.is_folded \
     AND ch.embedded_with IS DISTINCT FROM $2 \
     AND NOT EXISTS ( \
         SELECT 1 FROM kb_erased_content ec \
          JOIN kb_chunk_content cc ON cc.chunk_id = ch.id \
           AND cc.content = '' \
          WHERE ec.content_hash = ch.content_hash) \
     AND NOT EXISTS ( \
         SELECT 1 FROM kb_resources er \
          WHERE er.id = ch.resource_id AND er.erased_at IS NOT NULL)";

// STALE_CHUNK_PREDICATE cannot itself interpolate the exclusion const (`const &str` has no
// concatenation), so its inline copy is pinned to the const by the test in
// `predicate_pins` — the pin is what makes them one spelling in practice.

/// The drain's vector write-back: the vector and its `embedded_with` provenance, together, for one
/// chunk. The drain reads its candidates under [`STALE_CHUNK_PREDICATE`] long before it writes: it
/// reads up to a budget of chunks' prose, runs one batched inference, and only then writes each
/// vector back. Whatever changed in between, the write re-checks on the target row, so a vector
/// computed from prose that has since been removed never lands.
///
/// - **Currency** (spec 2026-09-28 D11). The chunk must still be current and its block not
///   folded. The block history scrub empties exactly the chunks that stopped being current, or
///   whose block was folded, in that window: a `block_mutate` supersedes the chunk, the scrub
///   nulls its prose, header path and vector, and a write-back keyed only on the chunk id would
///   put a vector computed from the scrubbed prose back onto the emptied row. `is_current` is a
///   column of the target row, so a concurrent supersede is re-read on the newest row version.
///   The block's fold is read from the statement's snapshot: a fold is a non-key update, so
///   `FOR KEY SHARE` does not wait on it. A concurrent fold on a resource the scrub can reach is
///   still caught: a `replaces_body` mutate and a re-block retire or reparent the folded block's
///   current chunks in the same transaction, and the `is_current` re-check sees that change to
///   the target row. A charter's fold leaves its chunks current, and the scrub refuses charters.
/// - **Erasure** (spec 2026-09-28 D13). The `EXISTS … FOR KEY SHARE` re-reads the resource row
///   under a lock that conflicts only with the resource-erasure act's `FOR UPDATE`: a write-back
///   that races the act waits for it, then writes nothing.
/// - **Text** (migration `20261231000200`). The chunk must still hold text. A person erasure empties
///   a charter's chunks and keeps them current and its row live, so neither clause above refuses
///   them. This one is read from the statement's snapshot, so it is settled only when the statement
///   starts with the resource row already locked: [`write_back_vector`].
///
/// A const so the erasure and block history scrub witnesses run this exact statement.
pub const CHUNK_EMBEDDING_WRITE_BACK: &str =
    "UPDATE kb_chunks SET embedding = $1::vector, embedded_with = $2 WHERE id = $3 \
     AND kb_chunks.is_current \
     AND EXISTS (SELECT 1 FROM kb_content_blocks b \
                  WHERE b.id = kb_chunks.block_id AND NOT b.is_folded \
                  FOR KEY SHARE) \
     AND EXISTS (SELECT 1 FROM kb_resources r \
                  WHERE r.id = kb_chunks.resource_id AND r.erased_at IS NULL \
                  FOR KEY SHARE) \
     AND EXISTS (SELECT 1 FROM kb_chunk_content cc \
                  WHERE cc.chunk_id = kb_chunks.id AND cc.content <> '')";

/// Run [`CHUNK_EMBEDDING_WRITE_BACK`] for one chunk of `resource_id`, behind that resource's row lock.
/// Returns whether the vector landed.
///
/// The lock is a statement of its own, so the write-back's snapshot is taken after any act it waited
/// for and sees the text that act emptied. One transaction per chunk: several chunk rows held at once
/// could deadlock with an update of the same body.
pub async fn write_back_vector(
    pool: &PgPool,
    resource_id: Uuid,
    chunk_id: Uuid,
    vector: &str,
    model: &str,
) -> Result<bool> {
    let mut tx = pool.begin().await?;
    sqlx::query_scalar!(
        "SELECT id FROM kb_resources WHERE id = $1 FOR KEY SHARE",
        resource_id
    )
    .fetch_optional(&mut *tx)
    .await?;
    let written = sqlx::query(CHUNK_EMBEDDING_WRITE_BACK)
        .bind(vector)
        .bind(model)
        .bind(chunk_id)
        .execute(&mut *tx)
        .await?
        .rows_affected();
    tx.commit().await?;
    Ok(written > 0)
}

/// The drain's stamp for blank chunks: provenance with no vector, for chunks whose content has
/// nothing to embed (see [`embed_resource_chunks`]). It carries the same write-time guards as
/// [`CHUNK_EMBEDDING_WRITE_BACK`], for the same reason: the candidates were read before the write.
/// Returns the rows stamped.
///
/// A function so the block history scrub witness runs this exact statement.
pub async fn stamp_blank_chunks(pool: &PgPool, model: &str, chunk_ids: &[Uuid]) -> Result<u64> {
    let stamped = sqlx::query!(
        "UPDATE kb_chunks SET embedded_with = $1 WHERE id = ANY($2) \
         AND kb_chunks.is_current \
         AND EXISTS (SELECT 1 FROM kb_content_blocks b \
                      WHERE b.id = kb_chunks.block_id AND NOT b.is_folded \
                      FOR KEY SHARE) \
         AND EXISTS (SELECT 1 FROM kb_resources r \
                      WHERE r.id = kb_chunks.resource_id AND r.erased_at IS NULL \
                      FOR KEY SHARE)",
        model,
        chunk_ids,
    )
    .execute(pool)
    .await?
    .rows_affected();
    Ok(stamped)
}

/// Default chunk allowance for ONE dispatch invocation — **not** per resource.
///
/// The distinction is the whole point. The drain runs inside a serverless function with a wall-clock
/// limit, and `dispatch_tick` claims `DEFAULT_EMBED_DISPATCH_CAP` (5) resources and embeds them
/// SERIALLY in a single invocation. A per-resource budget of 64 would therefore permit 5 x 64 = 320
/// chunks per invocation — and the server runs ONNX single-threaded (`INTRA_THREADS_DEFAULT = 1`),
/// with no `maxDuration` declared in vercel.json. That is not a bound; it is the same cliff, moved.
///
/// So the caller threads ONE allowance across the whole claimed batch (see `dispatch_tick`), and a
/// resource that exhausts it is re-enqueued to resume next tick. Progress stays monotonic regardless
/// of resource size — prod's largest holds **939** chunks — and the per-invocation ceiling is a number
/// you can actually reason about against a timeout.
///
/// Deliberately conservative, and tunable without a rebuild via `TEMPER_EMBED_CHUNK_BUDGET`: the right
/// value depends on the function's real wall-clock limit and the box's real ms/chunk, neither of which
/// is measured yet (task `019f5892`). Raise it once they are.
pub const EMBED_CHUNK_BUDGET: i64 = 64;

/// Env override for the per-invocation chunk allowance.
pub const EMBED_CHUNK_BUDGET_ENV: &str = "TEMPER_EMBED_CHUNK_BUDGET";

/// Resolve the per-invocation chunk allowance. A malformed or zero value falls back to the default
/// rather than silently disabling the bound.
pub fn resolve_chunk_budget() -> i64 {
    std::env::var(EMBED_CHUNK_BUDGET_ENV)
        .ok()
        .and_then(|raw| raw.trim().parse::<i64>().ok())
        .filter(|n| *n > 0)
        .unwrap_or(EMBED_CHUNK_BUDGET)
}

/// One resource's drain progress: what this call embedded, and what it left behind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EmbedProgress {
    /// Chunks embedded by this call.
    pub embedded: u64,
    /// Stale chunks still outstanding for this resource. **Non-zero ⇒ the job is not done** and must
    /// stay queued: completing it here would strand every chunk past the budget.
    pub remaining: u64,
}

impl EmbedProgress {
    /// Nothing stale left — the caller may complete the job.
    pub fn is_complete(&self) -> bool {
        self.remaining == 0
    }
}

/// Embed up to [`EMBED_CHUNK_BUDGET`] stale chunks of ONE resource — the per-job body of the
/// async-embed worker (issue #299), widened to double as the re-embed drain.
///
/// Returns what it did and what remains; the caller completes the job only when
/// [`EmbedProgress::is_complete`]. Idempotent: a fully-fresh resource embeds 0 and reports 0 remaining.
///
/// Chunks are embedded in **one batched `embed_texts` call**, not one call each. The previous
/// per-chunk loop paid the full ORT dispatch overhead 939 times for a large resource; batching is the
/// difference between a drain that finishes inside the function's time budget and one that does not.
pub async fn embed_resource_chunks(
    pool: &PgPool,
    resource_id: Uuid,
    budget: i64,
) -> Result<EmbedProgress> {
    let model = temper_ingest::embed::EXPECTED_MODEL_SHA256;
    // A caller with nothing left to spend must still report what remains, so the job is re-enqueued
    // rather than completed as if it were done.
    if budget <= 0 {
        return Ok(EmbedProgress {
            embedded: 0,
            remaining: count_stale_chunks(pool, resource_id).await?,
        });
    }

    let sql = format!(
        "SELECT ch.id AS chunk_id, cc.content \
         FROM kb_chunks ch \
         JOIN kb_chunk_content cc ON cc.chunk_id = ch.id \
         JOIN kb_content_blocks b ON b.id = ch.block_id \
         WHERE ch.resource_id = $1 AND {STALE_CHUNK_PREDICATE} \
         ORDER BY ch.chunk_index \
         LIMIT $3"
    );
    let rows = sqlx::query(&sql)
        .bind(resource_id)
        .bind(model)
        .bind(budget)
        .fetch_all(pool)
        .await?;

    // An empty/whitespace chunk has nothing to embed but must not be re-selected forever — it would
    // pin `remaining` above zero and the job would never complete. Stamp it with the current model and
    // leave the vector NULL: provenance now says "this build considered it and there was nothing to
    // embed", and because the stale predicate keys on `embedded_with` ALONE (no `embedding IS NULL`
    // disjunct — see STALE_CHUNK_PREDICATE), it genuinely stops matching.
    let mut to_embed: Vec<(Uuid, String)> = Vec::with_capacity(rows.len());
    let mut blank: Vec<Uuid> = Vec::new();
    for row in rows {
        let chunk_id: Uuid = row.get("chunk_id");
        let content: String = row.get("content");
        if content.trim().is_empty() {
            blank.push(chunk_id);
        } else {
            to_embed.push((chunk_id, content));
        }
    }

    if !blank.is_empty() {
        stamp_blank_chunks(pool, model, &blank).await?;
    }

    let mut embedded = 0u64;
    if !to_embed.is_empty() {
        // ONNX inference is CPU-bound and blocking; run it on the blocking pool via `spawn_blocking`
        // rather than inline on the async executor. Inline, a 64-chunk single-threaded embed pins a
        // tokio worker for its full duration — starving every other task the runtime is driving on
        // that thread (the same reason `warm_embedder` already wraps its embed). The DB reads/writes
        // around it stay async; only the inference moves off-executor, so the strings are handed to
        // the closure by value and the vectors come back for the async UPDATE loop below.
        let (chunk_ids, texts): (Vec<Uuid>, Vec<String>) = to_embed.into_iter().unzip();
        let vectors = tokio::task::spawn_blocking(move || {
            let refs: Vec<&str> = texts.iter().map(String::as_str).collect();
            temper_ingest::embed::embed_texts(&refs)
        })
        .await
        .map_err(|e| anyhow::anyhow!("embed inference task panicked: {e}"))??;
        if vectors.len() != chunk_ids.len() {
            anyhow::bail!(
                "embed_texts returned {} vectors for {} chunks",
                vectors.len(),
                chunk_ids.len()
            );
        }

        for (chunk_id, emb) in chunk_ids.iter().zip(&vectors) {
            let vec_lit = format!(
                "[{}]",
                emb.iter()
                    .map(|f| f.to_string())
                    .collect::<Vec<_>>()
                    .join(",")
            );
            // Vector and provenance are written together, always. Writing the vector without the stamp
            // would leave the chunk permanently stale and re-embedded on every tick forever.
            // Counted only when the row was written: a write-back its guards refused embedded
            // nothing.
            let written = write_back_vector(pool, resource_id, *chunk_id, &vec_lit, model).await?;
            embedded += u64::from(written);
        }
    }

    Ok(EmbedProgress {
        embedded,
        remaining: count_stale_chunks(pool, resource_id).await?,
    })
}

/// Stale chunks outstanding for one resource, under the same predicate the drain embeds by.
pub async fn count_stale_chunks(pool: &PgPool, resource_id: Uuid) -> Result<u64> {
    // Joins kb_chunk_content for the same reason the embed SELECT does — the two MUST select exactly
    // the same rows. If this counted a chunk the embed query cannot see (one with no content row), the
    // job's `remaining` would never reach zero and it would re-enqueue forever, embedding nothing.
    let sql = format!(
        "SELECT count(*) FROM kb_chunks ch \
         JOIN kb_chunk_content cc ON cc.chunk_id = ch.id \
         JOIN kb_content_blocks b ON b.id = ch.block_id \
         WHERE ch.resource_id = $1 AND {STALE_CHUNK_PREDICATE}"
    );
    let n: i64 = sqlx::query_scalar(&sql)
        .bind(resource_id)
        .bind(temper_ingest::embed::EXPECTED_MODEL_SHA256)
        .fetch_one(pool)
        .await?;
    Ok(n as u64)
}

#[cfg(test)]
mod predicate_pins {
    use super::*;

    #[test]
    fn stale_chunk_predicate_carries_the_erased_hash_exclusion() {
        assert!(
            STALE_CHUNK_PREDICATE.contains(ERASED_HASH_EXCLUSION),
            "STALE_CHUNK_PREDICATE drifted from ERASED_HASH_EXCLUSION — the exclusion is ONE \
             clause (D4 arm 2); interpolate the const, never re-spell it"
        );
    }
}
