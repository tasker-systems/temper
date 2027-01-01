//! Shared business logic for cloud ingest operations.
//!
//! Pure helpers consumed by cloud-mode paths: body chunking, frontmatter
//! construction from server resources, body normalization, and URL fetch.
//! Manifest-coupled and local-vault helpers were removed in Chunk 7
//! (Tasks 5 + 8); the sync/manifest stack is retired in Task 7.

use crate::error::{Result, TemperError};

// ---------------------------------------------------------------------------
// One-shot vs segmented ingest mode (streaming-resumable ingestion, Beat 3)
// ---------------------------------------------------------------------------

/// Which create path a body of `source_len` bytes takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IngestMode {
    /// At or under the budget: the existing single-block `create_resource`/`/api/ingest`
    /// path, unchanged.
    OneShot,
    /// Over the budget: stream through `segment_reader` + the segmented begin/append/
    /// finalize endpoints.
    Segmented,
}

/// The size-threshold seam between the one-shot and segmented create paths — a body at or
/// under `budget` bytes is `OneShot`; anything larger is `Segmented`. Pure and side-effect
/// free so the threshold is unit-testable without a client/runtime; `run_segmented_create`
/// and its call site (`commands::resource::create`) are the wired consumer.
pub fn ingest_mode(source_len: usize, budget: usize) -> IngestMode {
    if source_len <= budget {
        IngestMode::OneShot
    } else {
        IngestMode::Segmented
    }
}

// ---------------------------------------------------------------------------
// Slug / body helpers
// ---------------------------------------------------------------------------

/// Slugify a title for use in URIs and slugs.
///
/// Delegates to `temper_workflow::operations::sluggify` — the one slug function,
/// shared with decorated-ref decoration so URIs/filenames and ref decorations
/// can never drift apart.
pub fn slug_from_title(title: &str) -> String {
    temper_workflow::operations::sluggify(title)
}

/// Body trio extracted from raw markdown — the chunk + hash output that
/// goes onto IngestPayload (cloud create) or ResourceUpdateRequest (cloud update).
#[derive(Debug)]
pub struct BodyChunks {
    pub content_hash: String,
    pub chunks_packed: String,
}

/// Compute (content_hash, chunks_packed) from raw markdown without
/// vault/manifest side effects. Single source of truth for chunk + hash
/// extraction; used by the create and update writes in `actions/resource_write.rs`.
#[cfg(feature = "embed")]
pub fn compute_body_chunks(content: &str) -> Result<BodyChunks> {
    use temper_core::types::ingest::pack_chunks;
    use temper_ingest::pipeline::prepare_markdown;

    let content_hash = temper_core::hash::compute_body_hash(content);
    let packed_chunks = prepare_markdown(content)
        .map_err(|e| TemperError::Extraction(format!("embedding failed: {e}")))?;
    let chunks_packed = pack_chunks(&packed_chunks)
        .map_err(|e| TemperError::Extraction(format!("chunk packing failed: {e}")))?;
    Ok(BodyChunks {
        content_hash,
        chunks_packed,
    })
}

// ---------------------------------------------------------------------------
// Segmented (streaming) create orchestration (Beat 3)
// ---------------------------------------------------------------------------

/// Chunk `text` (already prefix-seeded by the caller) and embed+pack it into the
/// `chunks_packed` wire format — the per-segment twin of
/// `temper_ingest::pipeline::prepare_markdown`, operating on chunks the caller already
/// produced (via `chunk_markdown_with_prefix`) rather than re-chunking, since
/// `prepare_markdown` only knows the unprefixed `chunk_markdown`.
#[cfg(feature = "embed")]
fn embed_and_pack(chunks: &[temper_ingest::chunk::ChunkData]) -> Result<String> {
    use temper_core::types::ingest::{pack_chunks, PackedChunk};

    if chunks.is_empty() {
        return Err(TemperError::Extraction(
            "segment produced no chunks".to_string(),
        ));
    }
    let texts: Vec<&str> = chunks.iter().map(|c| c.content.as_str()).collect();
    let embeddings = temper_ingest::embed::embed_texts(&texts)
        .map_err(|e| TemperError::Extraction(format!("embed segment: {e}")))?;
    if embeddings.len() != chunks.len() {
        return Err(TemperError::Extraction(format!(
            "chunk/embedding count mismatch: {} chunks, {} embeddings",
            chunks.len(),
            embeddings.len()
        )));
    }
    let packed: Vec<PackedChunk> = chunks
        .iter()
        .zip(embeddings)
        .map(|(chunk, embedding)| PackedChunk {
            chunk_index: chunk.chunk_index,
            header_path: chunk.header_path.clone(),
            heading_depth: chunk.heading_depth,
            content: chunk.content.clone(),
            content_hash: chunk.content_hash.clone(),
            embedding,
            // Declare the model this CLI embedded with — the server stores these vectors verbatim and
            // has no other way to know their provenance. `embed_texts` verified the loaded model's
            // sha256 against this same constant, so the declaration is checked, not asserted.
            embedded_with: Some(temper_ingest::embed::EXPECTED_MODEL_SHA256.to_owned()),
        })
        .collect();
    pack_chunks(&packed).map_err(|e| TemperError::Extraction(format!("pack segment chunks: {e}")))
}

/// The local, no-network plan for a segmented create: every segment the source splits into,
/// each one's already-chunked `ChunkData` (needed later for embedding), its local `(seq,
/// block-merkle)` identity (matching what the server will report back for the same segment,
/// per `temper_ingest::merkle`), and the resource-level `body_hash` finalize will validate
/// against. Computing this is cheap (chunking only, no embedding) — it exists so
/// `run_segmented_create` can diff against a resumed session's landed set *before* doing any
/// expensive work, and so this planning step is unit-testable without a client or runtime.
#[cfg(feature = "embed")]
struct SegmentPlan {
    segments: Vec<temper_ingest::stream::Segment>,
    chunked: Vec<Vec<temper_ingest::chunk::ChunkData>>,
    infos: Vec<temper_core::types::ingest::SegmentInfo>,
    expected_body_hash: String,
}

/// Split `content` into segments (`temper_ingest::stream::segment_reader`) and chunk each one
/// (`temper_ingest::chunk::chunk_markdown_with_prefix`) up front. Pure aside from the
/// `io::Result` `segment_reader` threads through (there is no actual I/O for an in-memory
/// `Cursor` source — it never fails in practice, but the reader is generic over any
/// `BufRead`).
#[cfg(feature = "embed")]
fn plan_segments(content: &str, budget: usize) -> Result<SegmentPlan> {
    use temper_core::types::ingest::SegmentInfo;

    let segments: Vec<temper_ingest::stream::Segment> =
        temper_ingest::stream::segment_reader(std::io::Cursor::new(content.as_bytes()), budget)
            .collect::<std::io::Result<Vec<_>>>()
            .map_err(|e| TemperError::Extraction(format!("segment source: {e}")))?;
    if segments.is_empty() {
        return Err(TemperError::Extraction(
            "segmented create with an empty body".to_string(),
        ));
    }

    let mut infos: Vec<SegmentInfo> = Vec::with_capacity(segments.len());
    let mut chunked: Vec<Vec<temper_ingest::chunk::ChunkData>> = Vec::with_capacity(segments.len());
    for seg in &segments {
        let chunks =
            temper_ingest::chunk::chunk_markdown_with_prefix(&seg.text, &seg.initial_breadcrumb);
        let chunk_hashes: Vec<String> = chunks.iter().map(|c| c.content_hash.clone()).collect();
        infos.push(SegmentInfo {
            seq: seg.seq,
            content_hash: temper_ingest::merkle::block_merkle(&chunk_hashes),
            bytes_sha256: None,
            bytes_len: None,
        });
        chunked.push(chunks);
    }
    let expected_body_hash = temper_ingest::merkle::resource_body_hash(
        &infos
            .iter()
            .map(|s| s.content_hash.clone())
            .collect::<Vec<_>>(),
    );

    Ok(SegmentPlan {
        segments,
        chunked,
        infos,
        expected_body_hash,
    })
}

/// Per-stage wall-clock accounting for a segmented create, printed to stderr when
/// `TEMPER_INGEST_TIMING=1`.
///
/// This exists to make the embed→upload overlap **provable** rather than asserted. The
/// pipeline's whole claim is that upload time hides behind the next segment's embed, and
/// that claim is not testable by stopwatching the command: the gain (~5s) is smaller than
/// prod's run-to-run variance (~±10s). What IS decisive is the identity
///
/// ```text
/// serial:    wall ≈ embed + upload
/// pipelined: wall ≈ embed + (one upload's worth of tail)
/// ```
///
/// so if `embed + upload - wall` is close to the total upload time, the legs overlapped. The
/// counters are summed across the concurrent halves, which is exactly what makes the
/// comparison work — each half measures only its own blocking time.
#[cfg(feature = "embed")]
#[derive(Debug, Default)]
struct StageTiming {
    embed: std::time::Duration,
    upload: std::time::Duration,
    segments: usize,
    chunks: usize,
}

#[cfg(feature = "embed")]
impl StageTiming {
    fn enabled() -> bool {
        std::env::var("TEMPER_INGEST_TIMING")
            .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
            .unwrap_or(false)
    }

    fn report(&self, wall: std::time::Duration) {
        if !Self::enabled() {
            return;
        }
        let (embed, upload, wall) = (
            self.embed.as_secs_f64(),
            self.upload.as_secs_f64(),
            wall.as_secs_f64(),
        );
        // Time the pipeline actually hid: how much of the two legs' summed work did NOT show
        // up on the clock. ~0 means they ran serially; ~upload means upload hid behind embed.
        let overlapped = (embed + upload - wall).max(0.0);
        eprintln!(
            "[ingest-timing] segments={} chunks={} wall={wall:.2}s embed={embed:.2}s \
             upload={upload:.2}s | overlapped={overlapped:.2}s of {upload:.2}s upload \
             ({:.0}% hidden)",
            self.segments,
            self.chunks,
            if upload > 0.0 {
                overlapped / upload * 100.0
            } else {
                0.0
            },
        );
    }
}

/// Parameters for [`run_segmented_create`], bundled per the >5-domain-params rule: the client to
/// dispatch through, the vault root for the resume manifest, the create as every door expresses
/// it (its `content` is the whole body; segment 0 is cut from it here), and the segment budget.
#[cfg(feature = "embed")]
pub struct SegmentedCreateParams<'a> {
    pub client: &'a temper_client::TemperClient,
    pub vault_root: &'a std::path::Path,
    pub input: &'a temper_workflow::shaping::CreateInput,
    pub budget: usize,
    /// Whether `input.idempotency_key` is the caller's own (`--idempotency-key`) rather than one
    /// minted for this invocation. A resume under a different saved key refuses a given key.
    pub key_given: bool,
}

/// Inputs to [`begin_segmented_attempt`], bundled per the >5-domain-params rule.
#[cfg(feature = "embed")]
struct BeginAttempt<'a> {
    client: &'a temper_client::TemperClient,
    input: &'a temper_workflow::shaping::CreateInput,
    /// Segment 0's raw text (the create-path body block).
    seg0_text: String,
    /// Segment 0's already-chunked `ChunkData`, embedded + packed inside the call.
    seg0_chunks: &'a [temper_ingest::chunk::ChunkData],
    /// Total segment count, for the begin marker's `total_blocks_hint`.
    total_segments: usize,
    budget: usize,
    source_hash: &'a str,
    /// The key to send — this attempt's freshly-minted one on a fresh session, or the manifest's
    /// PERSISTED one on a resume-replay (they can differ; the persisted one is what converges).
    key: uuid::Uuid,
}

/// Embed segment 0, build the begin payload under `p.key`, and dispatch `begin_segmented`.
///
/// Shared by the fresh-session begin and the resume-replay begin (a prior attempt whose begin ack
/// was lost, issue #581 rung 3-C). The key is set on the payload explicitly rather than trusting the
/// command's own field: on a resume it is the key the interrupted attempt PERSISTED in the manifest,
/// which may differ from the command's freshly-minted one, and replaying that exact key is what
/// makes a lost-ack begin converge on the already-committed resource (via `(owner, key)` dedup)
/// instead of minting a duplicate.
///
/// Returns the response plus the embed and upload durations so the caller folds them into its
/// stage-timing counters exactly as the inline path used to.
#[cfg(feature = "embed")]
async fn begin_segmented_attempt(
    p: BeginAttempt<'_>,
) -> Result<(
    temper_core::types::ingest::SegmentedBeginResponse,
    std::time::Duration,
    std::time::Duration,
)> {
    let embed_start = std::time::Instant::now();
    let chunks_packed = embed_and_pack(p.seg0_chunks)?;
    let embed_elapsed = embed_start.elapsed();

    let segmented = temper_core::types::ingest::SegmentedBegin {
        total_blocks_hint: Some(p.total_segments as u32),
        block_budget: p.budget as u32,
        source_hash: Some(p.source_hash.to_string()),
    };
    // Shaped exactly as MCP's segmented begin is; only the content is segment 0's, the key is
    // this attempt's, and the chunks are the ones embedded just above.
    let mut input = p.input.clone();
    input.content = Some(p.seg0_text);
    input.idempotency_key = Some(p.key);
    let mut payload = temper_workflow::shaping::shape_segmented_begin(input, segmented);
    payload.chunks_packed = Some(chunks_packed);

    let upload_start = std::time::Instant::now();
    let response = p
        .client
        .ingest()
        .begin_segmented_reporting(&payload)
        .await
        .map_err(|failure| {
            if failure.may_have_applied {
                crate::reconcile_hint::record_write_may_have_landed();
            }
            crate::actions::runtime::client_err_to_temper(failure.error)
        })?;
    Ok((response, embed_elapsed, upload_start.elapsed()))
}

/// The segmented upload's answer to an append or finalize refused because the ingest has ended
/// (`ClientError::IngestEnded`, wire code `INGEST_ENDED`): the resource's ingest was cancelled or
/// abandoned on the server, and nothing can resume it. The resume manifest is then stale, and
/// `find_resumable` would match it on every re-run and resume straight into the same refusal, so it
/// is removed here and the user is told so; the next run starts a fresh upload. The ended
/// resource itself is left as it is (an operator ended it, and its record stays).
///
/// `None` for every other error, which the caller maps as before: a resumable `Conflict` keeps the
/// manifest so a re-run resumes the gap.
#[cfg(feature = "embed")]
fn ended_ingest_error(
    e: &temper_client::error::ClientError,
    manifest_path: &std::path::Path,
    title: &str,
) -> Option<TemperError> {
    let temper_client::error::ClientError::IngestEnded { message } = e else {
        return None;
    };
    let removed = match std::fs::remove_file(manifest_path) {
        Ok(()) => true,
        Err(err) => err.kind() == std::io::ErrorKind::NotFound,
    };
    let next = if removed {
        crate::output::progress_line(
            "  the upload was ended on the server and cannot be resumed; removed the local \
             resume record"
                .to_string(),
        );
        "The local resume record has been removed — re-run the same command to start a fresh \
         upload."
            .to_string()
    } else {
        format!(
            "The local resume record at {} could not be removed — delete it, then re-run the \
             same command to start a fresh upload.",
            manifest_path.display()
        )
    };
    Some(TemperError::IngestEnded(format!(
        "the upload of {title:?} cannot be resumed: {message}. {next}"
    )))
}

/// The resource this ingest is landing in, when it is already complete; else `None`, and the
/// ingest carries on.
///
/// A begin replayed by key returns the resource its key first created, whatever state it is in
/// now, and a manifest can name a resource finalized after the manifest's last write. A finished
/// resource answers with its finalized block set, which no longer lines up with this attempt's
/// segments, and an append into it is refused: so a finished resource is the answer, as a
/// replayed one-shot create's is. Its manifest is marked finalized, so no later run resumes it.
#[cfg(feature = "embed")]
async fn finished_earlier(
    client: &temper_client::TemperClient,
    resource_id: uuid::Uuid,
    manifest_path: &std::path::Path,
    manifest: &mut crate::actions::ingest_manifest::IngestManifest,
) -> Result<Option<temper_core::types::resource_view::ResourceView>> {
    let view = client
        .resources()
        .get(resource_id, None)
        .await
        .map_err(crate::actions::runtime::client_err_to_temper)?;
    if view.ingest_state != Some(temper_core::types::resource::IngestState::Complete) {
        return Ok(None);
    }
    manifest.finalized = true;
    crate::actions::ingest_manifest::store(manifest_path, manifest)?;
    crate::output::progress_line(
        "  already created by an earlier attempt with this idempotency key; nothing to upload"
            .to_string(),
    );
    Ok(Some(view))
}

/// Stream a large body (`input.content` over `budget` bytes) through the segmented ingest
/// endpoints: segment 0 lands via `begin_segmented` (the create path), segments `1..N` via
/// `append_block`, then `finalize`. Writes the `.temper/` resume manifest after every landed
/// segment.
///
/// Resumes an interrupted attempt for the *same* source: if an incomplete manifest already
/// matches this source's hash + budget (`ingest_manifest::find_resumable`), its `resource_id`
/// is reused and only the segments `GET .../blocks` doesn't already report are re-chunked,
/// re-embedded, and appended — durable segments are neither re-embedded nor re-sent. A body
/// whose freshly-computed hash doesn't match any local manifest simply begins a fresh session
/// (there is nothing to "clear": a stale manifest for since-changed content just never matches
/// and is left alone — see `find_resumable`'s doc comment).
///
/// Peak memory holds one segment's text + chunks + vectors at a time, never the whole body:
/// segments are chunked up front (cheap — no embedding) to compute the local `(seq,
/// content_hash)` identity used for the resume diff, but embedding/packing only runs for a
/// segment actually being sent.
#[cfg(feature = "embed")]
pub async fn run_segmented_create(
    params: SegmentedCreateParams<'_>,
) -> Result<temper_core::types::resource_view::ResourceView> {
    // `SegmentedBegin` is built inside `begin_segmented_attempt` (full path); only the append +
    // finalize payloads are constructed inline here.
    use temper_core::types::ingest::{AppendBlockPayload, FinalizePayload};

    let SegmentedCreateParams {
        client,
        vault_root,
        input,
        budget,
        key_given,
    } = params;

    let wall_start = std::time::Instant::now();
    // Counters, not a Mutex: the two halves run concurrently and each only records its OWN
    // blocking time, so summing them across the halves is precisely what exposes the overlap.
    let embed_ns = std::sync::atomic::AtomicU64::new(0);
    let upload_ns = std::sync::atomic::AtomicU64::new(0);
    let seg_count = std::sync::atomic::AtomicUsize::new(0);
    let chunk_count = std::sync::atomic::AtomicUsize::new(0);
    // A plain `fn`, not a closure: it captures nothing, so BOTH concurrent halves can call it
    // (a closure would be moved into whichever `async move` block touched it first).
    fn bump(c: &std::sync::atomic::AtomicU64, d: std::time::Duration) {
        c.fetch_add(d.as_nanos() as u64, std::sync::atomic::Ordering::Relaxed);
    }

    let content = input.content.as_deref().unwrap_or_default();
    let source_hash = temper_core::hash::sha256_hex(content.as_bytes());

    let SegmentPlan {
        segments,
        chunked,
        infos: local_infos,
        expected_body_hash,
    } = plan_segments(content, budget)?;

    // Progress to stderr (issue #420 item 4): a large ingest can run for minutes at 99% CPU with
    // no output, which is indistinguishable from a hang — the very thing that provoked the
    // kill-mid-upload in item 3. The segmented path only runs for large bodies, so a handful of
    // lines is proportionate. stderr, never stdout — stdout carries the JSON document.
    let total_segments = segments.len();
    crate::output::progress_line(format!(
        "ingesting large document: {total_segments} segments (~{} KB) — streaming to server",
        content.len() / 1024
    ));

    // The client key for THIS attempt (issue #581 rung 3-C): minted here, before begin, because the
    // pending manifest records it first. A resume overrides it with the key the interrupted
    // attempt persisted.
    let attempt_key = input.idempotency_key.unwrap_or_else(uuid::Uuid::now_v7);

    let existing =
        crate::actions::ingest_manifest::find_resumable(vault_root, &source_hash, budget as u32)?;

    // `manifest_path` is the ONE path every checkpoint below writes to. It is whatever
    // `find_resumable` returned for a resume (so a legacy `<resource_id>.json` is updated in place,
    // never orphaned), or `<attempt_key>.json` for a fresh session.
    let fresh_begin = existing.is_none();
    let (resource_id, mut manifest, landed, manifest_path) = match existing {
        Some((manifest_path, mut manifest)) => {
            // A resume continues under the key the interrupted attempt saved. A key the caller
            // chose that differs would go unsent, and unbound on the server, so a later retry with
            // it would create a second resource: refuse, naming the saved key. A minted key is
            // nobody's promise, so the resume proceeds and records the saved key for the hint.
            if key_given && manifest.idempotency_key != Some(attempt_key) {
                let saved = manifest.idempotency_key.map_or_else(
                    || "with no idempotency key".to_string(),
                    |k| format!("under idempotency key {k}"),
                );
                let resume = manifest.idempotency_key.map_or_else(
                    || "re-run without --idempotency-key to resume it".to_string(),
                    |k| format!("re-run with --idempotency-key {k} to resume it"),
                );
                return Err(TemperError::BadRequest(format!(
                    "an interrupted ingest of this same body is saved at {} {saved}, not \
                     {attempt_key}; {resume}, or delete that file to start a fresh create under \
                     {attempt_key}",
                    manifest_path.display()
                )));
            }
            crate::reconcile_hint::record_resumed_create_key(manifest.idempotency_key);
            // Resume. Prefer the resource id the interrupted attempt recorded; if its begin ack was
            // lost before it could record one, replay begin with the PERSISTED key so the server
            // converges on the committed resource — or mints fresh if the write never dispatched —
            // either way handing back the real id. Without this, a lost-ack begin would leave no
            // resource id, and a re-run would mint a duplicate: the exact hazard #581 names.
            let resource_id = match manifest.resource_id {
                Some(id) => id,
                None => {
                    let key = manifest.idempotency_key.ok_or_else(|| {
                        TemperError::Project(
                            "resume manifest has neither a resource id nor an idempotency key; \
                             cannot recover — delete it and re-run to start a fresh ingest"
                                .to_string(),
                        )
                    })?;
                    crate::output::progress_line(
                        "  resuming: begin was interrupted before it acknowledged — replaying it \
                         with the saved key"
                            .to_string(),
                    );
                    let (response, embed_d, upload_d) = begin_segmented_attempt(BeginAttempt {
                        client,
                        input,
                        seg0_text: segments[0].text.clone(),
                        seg0_chunks: &chunked[0],
                        total_segments: segments.len(),
                        budget,
                        source_hash: &source_hash,
                        key,
                    })
                    .await?;
                    bump(&embed_ns, embed_d);
                    bump(&upload_ns, upload_d);
                    seg_count.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    chunk_count.fetch_add(chunked[0].len(), std::sync::atomic::Ordering::Relaxed);
                    // Durably record the id BEFORE any append, so a second interruption resumes via
                    // `list_blocks` rather than replaying begin again.
                    manifest.resource_id = Some(response.resource_id);
                    manifest.correlation_id = Some(response.correlation_id);
                    crate::actions::ingest_manifest::store(&manifest_path, &manifest)?;
                    response.resource_id
                }
            };
            // Re-verify against the live server rather than trusting the on-disk cache — the
            // manifest may be stale if a prior attempt crashed between a server-side landing
            // and the next `store` call.
            let landed = client
                .ingest()
                .list_blocks(resource_id)
                .await
                .map_err(crate::actions::runtime::client_err_to_temper)?
                .blocks;
            manifest.blocks = landed.clone();
            crate::output::progress_line(format!(
                "  resuming: {}/{total_segments} segments already present",
                landed.len()
            ));
            (resource_id, manifest, landed, manifest_path)
        }
        None => {
            // Fresh session. Write a PENDING manifest keyed by the client key BEFORE begin, so a
            // begin whose ack is lost is still recoverable on a re-run: `find_resumable` matches by
            // source_hash and the resume branch above replays the persisted key. Segment 0 then
            // lands via begin_segmented (the create path) — there is no resource to append a block
            // to before this call returns one.
            let manifest_path =
                crate::actions::ingest_manifest::manifest_path(vault_root, attempt_key);
            let mut manifest = crate::actions::ingest_manifest::IngestManifest {
                idempotency_key: Some(attempt_key),
                resource_id: None,
                source_hash: source_hash.clone(),
                block_budget: budget as u32,
                segmenter_version: crate::actions::ingest_manifest::SEGMENTER_VERSION,
                correlation_id: None,
                blocks: Vec::new(),
                finalized: false,
            };
            crate::actions::ingest_manifest::store(&manifest_path, &manifest)?;

            let (response, embed_d, upload_d) = begin_segmented_attempt(BeginAttempt {
                client,
                input,
                seg0_text: segments[0].text.clone(),
                seg0_chunks: &chunked[0],
                total_segments: segments.len(),
                budget,
                source_hash: &source_hash,
                key: attempt_key,
            })
            .await?;
            bump(&embed_ns, embed_d);
            bump(&upload_ns, upload_d);
            seg_count.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            chunk_count.fetch_add(chunked[0].len(), std::sync::atomic::Ordering::Relaxed);

            manifest.resource_id = Some(response.resource_id);
            manifest.correlation_id = Some(response.correlation_id);
            manifest.blocks = response.blocks.clone();
            crate::actions::ingest_manifest::store(&manifest_path, &manifest)?;
            (
                response.resource_id,
                manifest,
                response.blocks,
                manifest_path,
            )
        }
    };

    // Whichever branch named the resource, it may be one an earlier attempt already finished: a
    // fresh begin replayed onto it by key, a resume of a manifest whose last write was lost after
    // finalize, or a retry after this very check failed. Asked once here, so every branch is
    // covered and none appends into a complete resource.
    if let Some(done) = finished_earlier(client, resource_id, &manifest_path, &mut manifest).await?
    {
        return Ok(done);
    }

    if fresh_begin {
        crate::output::progress_line(format!(
            "  uploaded segment {}/{total_segments} (resource created)",
            landed.len()
        ));
    }

    // Embed (CPU) and upload (network) used to strictly alternate: embed a segment, wait for
    // its POST, embed the next. On a 1.2 MB body that left the network idle for ~95s and the
    // CPU idle for ~6s. Overlap them: a bounded channel hands each embedded segment to an
    // uploader while the embedder is already grinding the next one.
    //
    // EXACTLY ONE APPEND IS EVER IN FLIGHT, and that is deliberate, not a limitation:
    //   - The measured prize is small. Uploads are ~6% of wall (embed is ~94%), so the
    //     ceiling on this overlap is `min(embed, upload)` — the *upload* leg — no matter how
    //     many uploaders you run. Fanning out to K>1 splits a 6% pie.
    //   - Concurrent appends to the SAME resource are a server-side hazard: the body_hash
    //     recompute is a read-modify-write over the whole resource. That is fixed now
    //     (row lock), but depth-1 never depended on the fix and cannot regress if it changes.
    // A capacity-1 channel is what enforces depth-1: the embedder blocks on `send` until the
    // uploader has taken the previous segment, so at most one segment is queued and one is
    // being POSTed.
    let missing_seqs = crate::actions::ingest_manifest::resume_gap(&local_infos, &landed);
    let mut chunked = chunked;
    let (tx, mut rx) = tokio::sync::mpsc::channel::<(u32, String)>(1);

    // Producer: embed each missing segment on the blocking pool. `embed_and_pack` is a
    // multi-second CPU call; running it directly in this async fn (as it used to) parks a
    // tokio worker thread for the duration.
    // Shared refs: `async move` would otherwise MOVE the atomics into the producer, leaving the
    // consumer and the final report with nothing. `&T` is Copy, so moving a reference is fine.
    let (embed_ns_ref, seg_count_ref, chunk_count_ref) = (&embed_ns, &seg_count, &chunk_count);
    let embed_side = async move {
        for seq in missing_seqs {
            let chunks = std::mem::take(&mut chunked[seq as usize]);
            let n_chunks = chunks.len();
            let embed_start = std::time::Instant::now();
            let packed = tokio::task::spawn_blocking(move || embed_and_pack(&chunks))
                .await
                .map_err(|e| TemperError::Extraction(format!("embed task panicked: {e}")))??;
            bump(embed_ns_ref, embed_start.elapsed());
            seg_count_ref.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            chunk_count_ref.fetch_add(n_chunks, std::sync::atomic::Ordering::Relaxed);
            // A send error means the uploader is gone (it hit an error and dropped `rx`);
            // stop embedding rather than burn CPU on segments nobody will upload.
            if tx.send((seq, packed)).await.is_err() {
                break;
            }
        }
        drop(tx); // closes the channel so the uploader's loop terminates
        Ok::<(), TemperError>(())
    };

    // Consumer: POST each embedded segment as it arrives, then checkpoint the resume manifest.
    let upload_side = async {
        let manifest = &mut manifest;
        while let Some((seq, chunks_packed)) = rx.recv().await {
            let idx = seq as usize;
            let append_payload = AppendBlockPayload {
                seq,
                content: segments[idx].text.clone(),
                content_hash: temper_core::hash::sha256_hex(segments[idx].text.as_bytes()),
                // The CLI always chunks + embeds client-side; the server-chunk branch is for
                // callers without an embedder (MCP).
                chunks_packed: Some(chunks_packed),
                // Whole-file streaming: the source is attributed once at begin (create-path
                // `--sources`), not per programmatically-cut segment.
                sources: Vec::new(),
            };
            let upload_start = std::time::Instant::now();
            let response = match client
                .ingest()
                .append_block(resource_id, &append_payload)
                .await
            {
                Ok(response) => response,
                Err(e) => {
                    return Err(ended_ingest_error(&e, &manifest_path, &input.title)
                        .unwrap_or_else(|| crate::actions::runtime::client_err_to_temper(e)))
                }
            };
            bump(&upload_ns, upload_start.elapsed());
            manifest.blocks = response.blocks;
            crate::output::progress_line(format!(
                "  uploaded segment {}/{total_segments}",
                manifest.blocks.len()
            ));
            crate::actions::ingest_manifest::store(&manifest_path, manifest)?;
        }
        Ok::<(), TemperError>(())
    };

    // Both halves run to completion; surface the embed error first, since an upload failure is
    // usually the *consequence* of one (the uploader sees a closed channel).
    let (embed_result, upload_result) = tokio::join!(embed_side, upload_side);
    embed_result?;
    upload_result?;

    let finalize_payload = FinalizePayload {
        expected_blocks: segments.len() as u32,
        expected_body_hash,
        // Integrity over the actual bytes. `source_hash` is the bare-hex sha256 of the full raw body
        // (computed above for manifest keying); after PR 2 the segments rejoin byte-exact, so
        // `concat(stored block bytes) == source` and this is the same value the finalize recompute
        // produces. Bare hex — matches the DB's `encode(sha256(...),'hex')`.
        expected_content_hash: Some(source_hash.clone()),
    };
    if let Err(e) = client
        .ingest()
        .finalize(resource_id, &finalize_payload)
        .await
    {
        // A content-integrity failure (HTTP 422) is NOT resumable: the committed bytes are wrong and
        // `block_append` refuses to overwrite a seq, so a re-run would resume straight back into the
        // same finalize failure. Discard the poisoned in_progress resource + the local resume manifest
        // and stop with an actionable error — a re-run then does a clean, fresh upload. An ingest
        // that has ended on the server (409 `INGEST_ENDED`) is not resumable either: its manifest
        // is removed (`ended_ingest_error`). (A resumable 409 — block-count / body_hash —
        // propagates unchanged, leaving the manifest so a re-run resumes the gap.)
        if let temper_client::error::ClientError::ContentIntegrity { message } = &e {
            crate::output::progress_line(
                "  integrity check FAILED — the stored bytes do not match the source; \
                 discarding the incomplete upload"
                    .to_string(),
            );
            let _ = client
                .resources()
                .delete(resource_id, &Default::default())
                .await;
            let _ = std::fs::remove_file(&manifest_path);
            return Err(TemperError::ContentIntegrity(format!(
                "upload integrity check failed for {:?}: {message}. The stored bytes do not match \
                 your source (corruption in transit or storage). The incomplete upload has been \
                 discarded — re-run the same command to retry with a fresh upload.",
                input.title
            )));
        }
        if let Some(ended) = ended_ingest_error(&e, &manifest_path, &input.title) {
            return Err(ended);
        }
        return Err(crate::actions::runtime::client_err_to_temper(e));
    }

    manifest.finalized = true;
    crate::actions::ingest_manifest::store(&manifest_path, &manifest)?;
    crate::output::progress_line(format!("  finalized: {total_segments} segments committed"));

    use std::sync::atomic::Ordering::Relaxed;
    StageTiming {
        embed: std::time::Duration::from_nanos(embed_ns.load(Relaxed)),
        upload: std::time::Duration::from_nanos(upload_ns.load(Relaxed)),
        segments: seg_count.load(Relaxed),
        chunks: chunk_count.load(Relaxed),
    }
    .report(wall_start.elapsed());

    client
        .resources()
        .get(resource_id, None)
        .await
        .map_err(crate::actions::runtime::client_err_to_temper)
}

// ---------------------------------------------------------------------------
// URL fetch
// ---------------------------------------------------------------------------

/// Fetch a URL to a temporary file, returning the path and inferred filename.
///
/// The response body is written to a temp file with the appropriate extension
/// (`.html` for HTML content, derived from URL path otherwise). The temp file
/// persists as long as the returned `TempPath` is alive.
pub async fn fetch_url_to_tempfile(url: &str) -> Result<(tempfile::TempPath, String)> {
    let response = reqwest::get(url)
        .await
        .map_err(|e| TemperError::Api(format!("fetch {url}: {e}")))?;

    if !response.status().is_success() {
        return Err(TemperError::Api(format!(
            "fetch {url}: HTTP {}",
            response.status()
        )));
    }

    // Determine file extension from content-type or URL path.
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();

    let extension = extension_from_content_type(&content_type)
        .or_else(|| extension_from_url(url))
        .unwrap_or("html");

    // Derive a display name from the URL path.
    let display_name = display_name_from_url(url);

    let mut tmp = tempfile::Builder::new()
        .suffix(&format!(".{extension}"))
        .tempfile()
        .map_err(|e| TemperError::Extraction(format!("create temp file: {e}")))?;

    let bytes = response
        .bytes()
        .await
        .map_err(|e| TemperError::Api(format!("read response body: {e}")))?;

    std::io::Write::write_all(&mut tmp, &bytes)
        .map_err(|e| TemperError::Extraction(format!("write temp file: {e}")))?;

    let path = tmp.into_temp_path();
    Ok((path, display_name))
}

/// Map a Content-Type header to a file extension.
fn extension_from_content_type(ct: &str) -> Option<&'static str> {
    let ct = ct.split(';').next().unwrap_or("").trim();
    match ct {
        "text/html" => Some("html"),
        "text/plain" => Some("txt"),
        "text/markdown" => Some("md"),
        "application/pdf" => Some("pdf"),
        _ => None,
    }
}

/// Extract a file extension from the URL path.
fn extension_from_url(url: &str) -> Option<&'static str> {
    let path = url.split('?').next().unwrap_or(url);
    let last_segment = path.rsplit('/').next().unwrap_or("");
    let ext = last_segment.rsplit('.').next().unwrap_or("");
    match ext {
        "html" | "htm" => Some("html"),
        "md" | "markdown" => Some("md"),
        "txt" => Some("txt"),
        "pdf" => Some("pdf"),
        _ => None,
    }
}

/// Derive a human-readable display name from a URL.
fn display_name_from_url(url: &str) -> String {
    let path = url
        .split("://")
        .nth(1)
        .unwrap_or(url)
        .split('?')
        .next()
        .unwrap_or(url);
    // Use the last meaningful path segment, or the domain
    let segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    match segments.last() {
        Some(&seg) if seg.contains('.') => {
            // Strip extension for title
            seg.rsplit_once('.')
                .map(|(name, _)| name)
                .unwrap_or(seg)
                .to_string()
        }
        Some(&seg) => seg.to_string(),
        None => path.to_string(),
    }
}

// ---------------------------------------------------------------------------
// Frontmatter construction
// ---------------------------------------------------------------------------

/// Build a complete `Frontmatter` from a server `ResourceView` plus the
/// caller-resolved canonical owner sigil.
///
/// `canonical_owner` is the value to write into `temper-owner`. The caller
/// is responsible for resolving the API's `@me` shorthand to
/// `@<profile.slug>`.
///
/// Combines resource-level fields (id, type, context, created, title) with
/// managed_meta fields (temper-* keys, stage, mode, effort, etc.) and
/// open_meta fields (user-defined keys: tags, relates_to, extends,
/// depends_on, and any other custom frontmatter) for complete frontmatter
/// that matches what the CLI would produce locally.
/// Bundled inputs for [`build_frontmatter_from_resource`]. `resource`,
/// `context`, `doc_type`, and `canonical_owner` are borrowed; `body` is
/// owned because it is moved into the new `Frontmatter`. `managed_meta` and
/// `open_meta` are the optional two metadata tiers.
#[derive(Debug)]
pub struct BuildFrontmatterParams<'a> {
    pub resource: &'a temper_core::types::resource_view::ResourceView,
    pub context: &'a str,
    pub doc_type: &'a str,
    pub canonical_owner: &'a str,
    pub body: String,
    pub managed_meta: Option<&'a serde_json::Value>,
    pub open_meta: Option<&'a serde_json::Value>,
}

pub fn build_frontmatter_from_resource(
    params: BuildFrontmatterParams<'_>,
) -> crate::error::Result<temper_workflow::frontmatter::Frontmatter> {
    use temper_workflow::frontmatter::{DocType, Frontmatter};

    let BuildFrontmatterParams {
        resource,
        context,
        doc_type,
        canonical_owner,
        body,
        managed_meta,
        open_meta,
    } = params;

    // Open tail (Task A2): don't fail-fast on an unrecognized doc_type — the
    // enum is only used (as `Frontmatter::new`'s seed) when recognized. For
    // an open-tail label, `Frontmatter::new` still needs *some* variant to
    // construct (its typed `doc_type` has no "unknown" case), so `Task` is
    // used as an inert scaffold and immediately overwritten below with the
    // real label. This local-vault projection is a non-authoritative cache
    // (see CLAUDE.md); the written `temper-type` value is what round-trips.
    let dt = doc_type.parse::<DocType>();
    let is_open_tail = dt.is_err();
    let mut fm = Frontmatter::new(dt.unwrap_or(DocType::Task), body);
    if is_open_tail {
        fm.set_managed_field(
            "temper-type",
            serde_json::Value::String(doc_type.to_string()),
        );
    }
    fm.set_managed_field(
        "temper-id",
        serde_json::Value::String(resource.id.to_string()),
    );
    fm.set_managed_field(
        "temper-context",
        serde_json::Value::String(context.to_string()),
    );
    fm.set_managed_field(
        "temper-created",
        serde_json::Value::String(resource.created.to_rfc3339()),
    );
    fm.set_managed_field(
        "temper-title",
        serde_json::Value::String(resource.title.clone()),
    );
    if !canonical_owner.is_empty() {
        fm.set_managed_field(
            "temper-owner",
            serde_json::Value::String(canonical_owner.to_string()),
        );
    }
    if let Some(obj) = managed_meta.and_then(|m| m.as_object()) {
        for (k, v) in obj {
            // System fields plus temper-title/temper-slug are set above from
            // resource-row columns; skip them as defense-in-depth so a drifted
            // managed_meta payload can't overwrite the canonical values.
            if temper_workflow::frontmatter::fields::SYSTEM_MANAGED_FIELDS.contains(&k.as_str())
                || k == "temper-title"
            {
                continue;
            }
            fm.set_managed_field(k, v.clone());
        }
    }
    if let Some(obj) = open_meta.and_then(|m| m.as_object()) {
        for (k, v) in obj {
            fm.set_open_field(k, v.clone());
        }
    }
    Ok(fm)
}

/// Normalize the markdown body to include the blank-line separator the
/// historical text-level `build_frontmatter` emitted between the closing
/// `---` and the first content line.
///
/// Old flow: `format!("---\n<yaml>---\n\n{content}")` — always a blank
/// line between the frontmatter fence and the body.
///
/// New flow: `Frontmatter::serialize()` produces `---\n<yaml>---\n{body}`,
/// so the caller must include the leading newline to preserve the
/// separator. This helper does that normalization conservatively: prepend
/// `\n` only if the content doesn't already start with one.
pub fn normalize_body_for_vault(content: &str) -> String {
    if content.is_empty() || content.starts_with('\n') {
        content.to_string()
    } else {
        format!("\n{content}")
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    // --- ingest_mode (one-shot vs segmented threshold) ---

    #[test]
    fn ingest_mode_at_or_under_budget_is_one_shot() {
        assert_eq!(ingest_mode(0, 262_144), IngestMode::OneShot);
        assert_eq!(ingest_mode(262_144, 262_144), IngestMode::OneShot);
    }

    #[test]
    fn ingest_mode_over_budget_is_segmented() {
        assert_eq!(ingest_mode(262_145, 262_144), IngestMode::Segmented);
        assert_eq!(ingest_mode(10_000_000, 262_144), IngestMode::Segmented);
    }

    #[test]
    fn ingest_mode_respects_a_custom_budget() {
        assert_eq!(ingest_mode(100, 100), IngestMode::OneShot);
        assert_eq!(ingest_mode(101, 100), IngestMode::Segmented);
    }

    // --- ended_ingest_error (the not-resumable 409's manifest cleanup) ---

    // FAILS IF an `INGEST_ENDED` refusal leaves the resume manifest in place (every re-run would
    // resume into the same 409), does not say the record was removed, or loses its code; or if a
    // resumable `Conflict` removes the manifest (a re-run could no longer resume the gap).
    #[cfg(feature = "embed")]
    #[test]
    fn an_ended_ingest_removes_the_resume_manifest_and_a_conflict_keeps_it() {
        use temper_client::error::ClientError;
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("attempt.json");

        std::fs::write(&path, "{}").expect("write manifest");
        let ended = ClientError::IngestEnded {
            message: "Conflict: ingest cancelled — the ingest has ended and is not resumable"
                .to_owned(),
        };
        let err =
            ended_ingest_error(&ended, &path, "Big Doc").expect("an ended ingest is answered");
        assert!(!path.exists(), "the stale manifest is removed");
        assert!(
            matches!(&err, TemperError::IngestEnded(m)
                if m.contains("not resumable") && m.contains("resume record has been removed")),
            "got {err:?}"
        );
        assert_eq!(err.code(), temper_core::error::INGEST_ENDED_CODE);

        std::fs::write(&path, "{}").expect("write manifest");
        let conflict = ClientError::Conflict {
            message: "landed 1 of 2 blocks".to_owned(),
        };
        assert!(ended_ingest_error(&conflict, &path, "Big Doc").is_none());
        assert!(path.exists(), "a resumable conflict keeps the manifest");
    }

    // --- plan_segments (local, no-network segmented-create planning) ---
    //
    // No ONNX runtime needed — chunking + merkle hashing only, no embedding — so these run
    // under plain `embed` (unlike the `test-embed`-gated `compute_body_chunks` tests below).

    #[cfg(feature = "embed")]
    #[test]
    fn plan_segments_splits_a_large_body_and_carries_breadcrumbs() {
        let content = "# Top\n\n".to_string() + &"filler line\n".repeat(200);
        let plan = plan_segments(&content, 256).expect("should succeed");

        assert!(plan.segments.len() > 1, "expected a mid-section split");
        assert_eq!(plan.segments.len(), plan.chunked.len());
        assert_eq!(plan.segments.len(), plan.infos.len());
        for (i, seg) in plan.segments.iter().enumerate() {
            assert_eq!(seg.seq as usize, i, "segments are seq-ordered");
        }
        assert_eq!(
            plan.infos[1].content_hash,
            temper_ingest::merkle::block_merkle(
                &plan.chunked[1]
                    .iter()
                    .map(|c| c.content_hash.clone())
                    .collect::<Vec<_>>()
            ),
            "each segment's local content_hash is its own block merkle"
        );
    }

    #[cfg(feature = "embed")]
    #[test]
    fn plan_segments_small_body_is_a_single_segment() {
        let plan = plan_segments("# H\n\nshort", 262_144).expect("should succeed");
        assert_eq!(plan.segments.len(), 1);
        assert_eq!(plan.infos.len(), 1);
        assert_eq!(plan.infos[0].seq, 0);
        // For exactly one segment, the resource body_hash is the double-sha256 over that
        // segment's own chunk-hash concatenation (see `merkle::resource_body_hash`'s doc).
        assert_eq!(
            plan.expected_body_hash,
            temper_ingest::merkle::resource_body_hash(std::slice::from_ref(
                &plan.infos[0].content_hash
            ))
        );
    }

    #[cfg(feature = "embed")]
    #[test]
    fn plan_segments_rejects_an_empty_body() {
        assert!(plan_segments("", 262_144).is_err());
    }

    #[cfg(feature = "embed")]
    #[test]
    fn plan_segments_partitions_the_source_exactly() {
        // The segments the CLI ships must concatenate back to the exact source bytes — CRLF
        // and the trailing newline included — or the "verbatim" bytes PR 3 stores would
        // already be normalized before they land.
        let body = "# Doc\r\n\r\n".to_string() + &"line of text\n".repeat(5_000);
        let plan = plan_segments(&body, 1024).expect("should succeed");
        assert!(plan.segments.len() > 1, "expected a multi-segment body");
        let rejoined: String = plan.segments.iter().map(|s| s.text.as_str()).collect();
        assert_eq!(
            rejoined, body,
            "segments must partition the source byte-exactly"
        );
    }

    #[cfg(feature = "embed")]
    #[test]
    fn plan_segments_is_deterministic() {
        let content = "# A\n".to_string() + &"body text here\n".repeat(500);
        let first = plan_segments(&content, 8192).expect("should succeed");
        let second = plan_segments(&content, 8192).expect("should succeed");
        assert_eq!(first.infos.len(), second.infos.len());
        for (a, b) in first.infos.iter().zip(second.infos.iter()) {
            assert_eq!(a.seq, b.seq);
            assert_eq!(a.content_hash, b.content_hash);
        }
        assert_eq!(first.expected_body_hash, second.expected_body_hash);
    }

    // --- Content hash ---

    #[test]
    fn content_hash_is_deterministic() {
        let content = "# Hello\n\nThis is a test document.\n";
        let hash1 = temper_core::hash::compute_body_hash(content);
        let hash2 = temper_core::hash::compute_body_hash(content);
        assert_eq!(hash1, hash2);
        assert!(hash1.starts_with("sha256:"));
        // "sha256:" prefix (7 chars) + 64 hex chars = 71 total
        assert_eq!(hash1.len(), 71);
    }

    #[test]
    fn content_hash_differs_for_different_content() {
        let hash_a = temper_core::hash::compute_body_hash("content A");
        let hash_b = temper_core::hash::compute_body_hash("content B");
        assert_ne!(hash_a, hash_b);
    }

    #[test]
    fn content_hash_has_sha256_prefix() {
        let hash = temper_core::hash::compute_body_hash("test");
        assert!(hash.starts_with("sha256:"));
        let hex_part = &hash[7..];
        assert!(hex_part.chars().all(|c| c.is_ascii_hexdigit()));
        assert!(hex_part.chars().all(|c| !c.is_uppercase()));
    }

    // --- URL helpers ---

    #[test]
    fn extension_from_content_type_html() {
        assert_eq!(extension_from_content_type("text/html"), Some("html"));
        assert_eq!(
            extension_from_content_type("text/html; charset=utf-8"),
            Some("html")
        );
    }

    #[test]
    fn extension_from_content_type_plain() {
        assert_eq!(extension_from_content_type("text/plain"), Some("txt"));
    }

    #[test]
    fn extension_from_content_type_unknown() {
        assert_eq!(extension_from_content_type("application/json"), None);
        assert_eq!(extension_from_content_type(""), None);
    }

    #[test]
    fn extension_from_url_with_extension() {
        assert_eq!(
            extension_from_url("https://example.com/docs/guide.html"),
            Some("html")
        );
        assert_eq!(
            extension_from_url("https://example.com/paper.pdf"),
            Some("pdf")
        );
    }

    #[test]
    fn extension_from_url_no_extension() {
        assert_eq!(extension_from_url("https://example.com/docs/guide"), None);
        assert_eq!(extension_from_url("https://example.com/"), None);
    }

    #[test]
    fn extension_from_url_with_query() {
        assert_eq!(
            extension_from_url("https://example.com/doc.html?version=2"),
            Some("html")
        );
    }

    #[test]
    fn display_name_from_url_path_segment() {
        assert_eq!(
            display_name_from_url("https://example.com/docs/getting-started.html"),
            "getting-started"
        );
    }

    #[test]
    fn display_name_from_url_no_extension() {
        assert_eq!(display_name_from_url("https://example.com/about"), "about");
    }

    #[test]
    fn display_name_from_url_root() {
        // Domain "example.com" is treated as a filename — dot stripped → "example"
        assert_eq!(display_name_from_url("https://example.com/"), "example");
    }

    fn test_resource_row() -> temper_core::types::resource_view::ResourceView {
        use temper_core::types::ids::{ContextId, ProfileId, ResourceId};
        temper_core::types::resource_view::ResourceView {
            body_token: None,
            id: ResourceId(uuid::Uuid::nil()),
            r#ref: String::new(),
            title: "Test".to_string(),
            origin_uri: "test://origin".to_string(),
            kb_context_id: Some(ContextId(uuid::Uuid::nil())),
            context_name: Some("temper".to_string()),
            context_slug: Some("temper".to_string()),
            context_owner_ref: Some("@me".to_string()),
            context_ref: None,
            cogmap_id: None,
            cogmap_name: None,
            doc_type_name: "research".to_string(),
            owner_handle: "@me".to_string(),
            owner_profile_id: ProfileId(uuid::Uuid::nil()),
            originator_profile_id: ProfileId(uuid::Uuid::nil()),
            is_active: true,
            created: chrono::Utc::now(),
            updated: chrono::Utc::now(),
            changed_by_me_at: None,
            body_hash: None,
            ingest_state: Some(temper_core::types::resource::IngestState::Complete),
            ingest_ended: None,
            body_storage: Some(temper_core::types::resource::BodyStorage::Derived),
            bytes_merkle: None,
            byte_blocks: None,
            managed_meta: temper_core::types::managed_meta::ManagedMeta::default(),
            open_meta: None,
            content: None,
            embedding_status: None,
            reach: None,
        }
        .with_derived_refs()
    }

    #[test]
    fn build_frontmatter_from_resource_writes_canonical_owner_for_at_me() {
        let resource = test_resource_row();
        // Caller is responsible for resolving @me -> @<slug> before calling.

        let fm = build_frontmatter_from_resource(BuildFrontmatterParams {
            resource: &resource,
            context: "temper",
            doc_type: "research",
            canonical_owner: "@j-cole-taylor",
            body: String::new(),
            managed_meta: None,
            open_meta: None,
        })
        .unwrap();

        let owner = fm
            .value()
            .get("temper-owner")
            .and_then(|v| v.as_str())
            .expect("temper-owner must be set");
        assert_eq!(
            owner, "@j-cole-taylor",
            "frontmatter must record the canonical owner the caller passed in, \
             not the API's @me shorthand"
        );
    }

    #[test]
    fn build_frontmatter_from_resource_passes_team_handle_through() {
        let resource = test_resource_row();

        let fm = build_frontmatter_from_resource(BuildFrontmatterParams {
            resource: &resource,
            context: "temper",
            doc_type: "research",
            canonical_owner: "+platform-eng",
            body: String::new(),
            managed_meta: None,
            open_meta: None,
        })
        .unwrap();

        let owner = fm
            .value()
            .get("temper-owner")
            .and_then(|v| v.as_str())
            .expect("temper-owner must be set");
        assert_eq!(owner, "+platform-eng");
    }

    #[test]
    fn build_frontmatter_from_resource_open_tail_doctype_passes_through() {
        // Open tail (Task A2): an unrecognized doc_type must not fail-fast
        // when projecting a resource fetched from the server into the local
        // vault cache — the written temper-type reflects the real label.
        let resource = test_resource_row();

        let fm = build_frontmatter_from_resource(BuildFrontmatterParams {
            resource: &resource,
            context: "temper",
            doc_type: "anecdote",
            canonical_owner: "@j-cole-taylor",
            body: String::new(),
            managed_meta: None,
            open_meta: None,
        })
        .expect("open-tail doctype should not fail-fast");

        let temper_type = fm
            .value()
            .get("temper-type")
            .and_then(|v| v.as_str())
            .expect("temper-type must be set");
        assert_eq!(
            temper_type, "anecdote",
            "unrecognized doctype must round-trip verbatim into the projected file"
        );
    }

    #[test]
    fn test_build_frontmatter_from_resource_preserves_arrays_and_objects() {
        let resource = test_resource_row();

        let meta = serde_json::json!({
            "depends_on": ["slug-a", "slug-b"],
            "extends": ["parent-doc"],
            "tags": ["rust", "graph"],
            "config": {"key": "value", "nested": true}
        });

        let fm = build_frontmatter_from_resource(BuildFrontmatterParams {
            resource: &resource,
            context: "temper",
            doc_type: "research",
            canonical_owner: "@me",
            body: String::new(),
            managed_meta: Some(&meta),
            open_meta: None,
        })
        .unwrap();
        let v = fm.value();

        let depends = v
            .get("depends_on")
            .and_then(|x| x.as_sequence())
            .expect("depends_on should be a sequence");
        let slugs: Vec<&str> = depends.iter().filter_map(|x| x.as_str()).collect();
        assert!(
            slugs.contains(&"slug-a"),
            "depends_on should contain slug-a. Got:\n{v:?}"
        );
        assert!(
            slugs.contains(&"slug-b"),
            "depends_on should contain slug-b. Got:\n{v:?}"
        );
        assert!(
            v.get("extends").is_some(),
            "extends array should be present. Got:\n{v:?}"
        );
        assert!(
            v.get("config").is_some(),
            "config object should be present. Got:\n{v:?}"
        );
    }

    #[test]
    fn test_build_frontmatter_emits_open_meta_arrays() {
        let resource = test_resource_row();

        let open_meta = serde_json::json!({
            "relates_to": ["task://foo", "task://bar"],
            "tags": ["alpha", "beta"],
        });

        let fm = build_frontmatter_from_resource(BuildFrontmatterParams {
            resource: &resource,
            context: "temper",
            doc_type: "research",
            canonical_owner: "@me",
            body: String::new(),
            managed_meta: None,
            open_meta: Some(&open_meta),
        })
        .unwrap();
        let v = fm.value();

        let relates = v
            .get("relates_to")
            .and_then(|x| x.as_sequence())
            .expect("relates_to should be a sequence");
        let entries: Vec<&str> = relates.iter().filter_map(|x| x.as_str()).collect();
        assert!(
            entries.contains(&"task://foo"),
            "relates_to should contain task://foo. Got:\n{v:?}"
        );
        assert!(
            entries.contains(&"task://bar"),
            "relates_to should contain task://bar. Got:\n{v:?}"
        );
        let tags = v
            .get("tags")
            .and_then(|x| x.as_sequence())
            .expect("tags should be a sequence");
        let tag_strs: Vec<&str> = tags.iter().filter_map(|x| x.as_str()).collect();
        assert!(
            tag_strs.contains(&"alpha"),
            "tags should contain alpha. Got:\n{v:?}"
        );
        assert!(
            tag_strs.contains(&"beta"),
            "tags should contain beta. Got:\n{v:?}"
        );
    }

    #[test]
    fn test_build_frontmatter_emits_open_meta_nested_objects() {
        let resource = test_resource_row();

        let open_meta = serde_json::json!({
            "custom_block": {"key": "value", "nested": {"inner": true}},
        });

        let fm = build_frontmatter_from_resource(BuildFrontmatterParams {
            resource: &resource,
            context: "temper",
            doc_type: "research",
            canonical_owner: "@me",
            body: String::new(),
            managed_meta: None,
            open_meta: Some(&open_meta),
        })
        .unwrap();
        let v = fm.value();

        let block = v
            .get("custom_block")
            .expect("custom_block should be present");
        assert_eq!(
            block.get("key").and_then(|x| x.as_str()),
            Some("value"),
            "nested key should be 'value'. Got:\n{block:?}"
        );
        let nested = block.get("nested").expect("nested should be present");
        assert_eq!(
            nested.get("inner").and_then(|x| x.as_bool()),
            Some(true),
            "deeply nested inner should be true. Got:\n{nested:?}"
        );
    }

    #[test]
    fn test_build_frontmatter_emits_both_tiers() {
        let resource = test_resource_row();

        let managed_meta = serde_json::json!({
            "stage": "draft",
            "effort": "M",
        });
        let open_meta = serde_json::json!({
            "relates_to": ["task://alpha"],
            "custom_tag": "hello",
        });

        let fm = build_frontmatter_from_resource(BuildFrontmatterParams {
            resource: &resource,
            context: "temper",
            doc_type: "research",
            canonical_owner: "@me",
            body: String::new(),
            managed_meta: Some(&managed_meta),
            open_meta: Some(&open_meta),
        })
        .unwrap();
        let v = fm.value();

        // Both tiers present
        assert!(
            v.get("stage").is_some(),
            "managed stage missing. Got:\n{v:?}"
        );
        assert!(
            v.get("effort").is_some(),
            "managed effort missing. Got:\n{v:?}"
        );
        assert!(
            v.get("relates_to").is_some(),
            "open relates_to missing. Got:\n{v:?}"
        );
        assert!(
            v.get("custom_tag").is_some(),
            "open custom_tag missing. Got:\n{v:?}"
        );

        // Canonical serialization places known open fields (Tier 3) before
        // schema-extra managed fields (Tier 4). Verify that identity/system
        // fields come before everything else — that's the invariant the
        // canonical ordering function guarantees.
        let serialized = fm.serialize().unwrap();
        let id_pos = serialized.find("temper-id:").expect("temper-id: present");
        let stage_pos = serialized.find("stage:").expect("stage: present");
        let effort_pos = serialized.find("effort:").expect("effort: present");
        let relates_pos = serialized.find("relates_to:").expect("relates_to: present");
        // Identity field must precede all data fields.
        assert!(
            id_pos < stage_pos.min(effort_pos).min(relates_pos),
            "identity fields must precede data fields. Got:\n{serialized}"
        );
    }

    #[test]
    #[cfg(feature = "test-embed")]
    fn compute_body_chunks_returns_hash_and_packed_chunks() {
        let content = "# Heading\n\nParagraph one.\n\nParagraph two.";
        let result = compute_body_chunks(content).expect("compute should succeed");
        assert_eq!(
            result.content_hash,
            temper_core::hash::compute_body_hash(content)
        );
        assert!(!result.chunks_packed.is_empty());
    }

    #[test]
    fn test_build_frontmatter_tolerates_none_open_meta() {
        let resource = test_resource_row();

        let managed_meta = serde_json::json!({
            "stage": "draft",
            "effort": "M",
        });

        let fm = build_frontmatter_from_resource(BuildFrontmatterParams {
            resource: &resource,
            context: "temper",
            doc_type: "research",
            canonical_owner: "@me",
            body: String::new(),
            managed_meta: Some(&managed_meta),
            open_meta: None,
        })
        .unwrap();
        let v = fm.value();

        assert_eq!(
            v.get("stage").and_then(|x| x.as_str()),
            Some("draft"),
            "stage should be rendered. Got:\n{v:?}"
        );
        assert_eq!(
            v.get("effort").and_then(|x| x.as_str()),
            Some("M"),
            "effort should be rendered. Got:\n{v:?}"
        );
        // Serialized form should have no blank lines inside the frontmatter block.
        let serialized = fm.serialize().unwrap();
        let inside = serialized
            .strip_prefix("---\n")
            .expect("leading ---")
            .split("\n---\n")
            .next()
            .expect("closing ---");
        for line in inside.lines() {
            assert!(
                !line.trim().is_empty(),
                "no blank lines expected inside frontmatter. Got:\n{serialized}"
            );
        }
    }
}
