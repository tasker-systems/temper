//! `/api/query`'s read path: embed, compile, run, hydrate, assemble.
//!
//! The layering this module completes. `temper-core` decides what a plan may be (`validate`);
//! `temper-substrate` turns a validated plan into one statement and runs it (`query_plan`,
//! `query_exec`) **without forming an opinion about what a stage meant**; and this module is where
//! the opinion belongs, because it is the only layer holding the composition and the act
//! declarations at the same time.
//!
//! # What is derived here rather than asked of the database
//!
//! Most of a `StageResult` is not a row. `act`, `orders_by`, `relation`, `input_source` and
//! `terms_applied` are properties of the PLAN and its declarations; only the rows, the counts and
//! the refusals come back from Postgres. One disclosure number is derived rather than measured,
//! and it is exact rather than approximate: `input_ids` for an upstream-fed stage is the upstream
//! stage's own produced tally — asking again would be asking the same statement the same question
//! twice. (`input_contributed` was a second derived number until ratification ⟨6⟩/9d removed the
//! field — see the tombstone on `StageResult`.)

use std::collections::{BTreeMap, HashMap, HashSet};

use sqlx::PgPool;
use uuid::Uuid;

use crate::backend::substrate_read::{begin_planned_per_call, embed_query_texts, QueryEmbedBatch};
use crate::error::{ApiError, ApiResult};
use temper_core::types::artifact_ask::{AskSession, ShapeContext, ShapeSuccessor, ValidatedAsk};
use temper_core::types::ids::{ProfileId, ResourceId, ShapeId};
use temper_core::types::query::ActDeclaration;
use temper_core::types::query::{
    applied_terms, declaration, text_to_embed, texts_to_embed, validate, ActName, ActRefusal,
    CombineNode, CombineOp, Composition, Extent, NarrowedBy, PlanRefusal, QueryResponse,
    RegionDisclosure, ResourceHit, ReturnSpec, Scoring, StageDisposition, StageInput, StageNode,
    StageOutput, StageResult, StageTrace, ValidatedComposition, ViaEntry,
};
use temper_core::types::query::{
    ArtifactAskPopulation, ArtifactAskTrace, BoundTerm, CompositionTrace, InputSource,
    StageInputTrace,
};
use temper_core::types::resource::SortOrder;
use temper_core::types::resource_view::{ResourceSection, ResourceView};
use temper_substrate::readback;
use temper_substrate::readback::query_exec::{
    execute, PopulationRow, QueryRows, StageIndex, TallyRow,
};
use temper_substrate::readback::query_plan::compile;

/// Run a validated composition and answer in the shape `POST /api/query` publishes.
///
/// **A caller's precomputed vector arrives on each stage's `intention.embedding`**, not as a
/// parameter here — spec ⟨7⟩. The CLI computes one because it links temper-ingest; the ruby gem,
/// the TypeScript package and MCP cannot, so the server embeds on their behalf, and **that step
/// runs BEFORE `validate`** (a `ValidatedComposition` is sealed, and filling vectors into it after
/// the fact would need a side-channel this contract refuses).
///
/// **This function does not perform that step — [`prepare`] does, and it is the only way this
/// crate reaches the argument.** Taking a `ValidatedComposition` is what makes that structural
/// rather than remembered: `validate` is the only constructor of the type (cross-crate privacy
/// seals it), and `prepare` = shape + embed + validate — so there is no way to reach here having
/// skipped the embed.
pub async fn run_composition(
    pool: &PgPool,
    principal: ProfileId,
    v: &ValidatedComposition,
) -> ApiResult<QueryResponse> {
    // A refusal from here is a compiler/validator contradiction, never a caller error — `validate`
    // has already refused everything a caller can get wrong. Rendering it as a 500 rather than a
    // 400 says so: telling a caller to fix a plan that is correct would send them in circles.
    //
    // **That reasoning governs the STATUS; it never governed the message.** `[fixed — 2026-08-26]`
    // This arm formatted `reason` and `detail` straight into `ApiError::Internal`, whose string is
    // the response body — the fourth site of the class `opaque` was written for on 2026-08-09, and
    // the only one that pass left standing. MCP forwards the message verbatim, so a compiler
    // contradiction handed an agent internal variant names. The detail still reaches the logs,
    // which is `opaque`'s whole job; only what the caller is told changes.
    let compiled = compile(v, principal).map_err(|r: PlanRefusal| {
        opaque(anyhow::anyhow!(
            "compiler refused a validated plan ({:?}): {}",
            r.reason,
            r.detail
        ))
    })?;
    let rows = execute(pool, &compiled).await.map_err(opaque)?;
    let hydrated = hydrate(pool, principal, v, &rows).await?;
    assemble(v, &rows, &hydrated)
}

/// Log the real failure; hand the caller nothing but the fact of it.
///
/// `[fixed — 2026-08-09]` These three sites formatted the underlying error into
/// `ApiError::Internal`, whose message goes STRAIGHT INTO THE RESPONSE BODY — so a composition
/// naming `follow-from` answered the caller with
/// `function __temper_unbound_act(uuid[]) does not exist`, and a mis-sized caller embedding would
/// answer with pgvector's dimension complaint. This crate's own `From<sqlx::Error> for ApiError`
/// redacts to "An internal error occurred" and logs the detail; these bypassed that convention.
/// Found in review. Not an RBAC hole — but internal function names and argument types are exactly
/// what this codebase refuses to echo everywhere else.
fn opaque(e: anyhow::Error) -> ApiError {
    let detail = e.to_string();
    tracing::error!(error = %crate::error::bounded(&detail), "query read failed");
    ApiError::Internal("An internal error occurred".to_string())
}

/// The tally row every stage number below is derived from — and a missing one fails the response.
///
/// `compile` emits one tally arm per stage in the plan, and each tally arm is a `FROM`-less
/// `SELECT` over a scalar `count(*)` that yields exactly one row even over an empty CTE — so
/// through [`run_composition`] a tally row exists for every stage [`stage_numbers`] can ever be
/// called with. Reaching this function without one means the compiler and the executor disagreed
/// about the plan: the same class of contradiction `run_composition`'s compile arm renders as a
/// 500, and for the same reason.
///
/// **The failure is the honest arm because `0` is a REAL tally value.** A refused stage's CTE is
/// `WHERE false` and tallies `produced = 0, unusable = 0`; a stage that asked and matched nothing
/// tallies the same. A defaulted zero for an absent row would be byte-identical on the wire to
/// those measured zeros — indistinguishable from "asked, found nothing" — so absence is never
/// substituted, it fails.
fn required_tally<'a>(stage: &str, rows: &'a StageIndex<'_>) -> ApiResult<&'a TallyRow> {
    rows.tally(stage).ok_or_else(|| {
        opaque(anyhow::anyhow!(
            "compiler/executor contradiction: no tally row for stage `{stage}`"
        ))
    })
}

/// The population row of a stage's `position`th artifact ask — and a missing one fails the
/// response, for [`required_tally`]'s reason.
///
/// `compile` emits one population arm per sealed ask of every stage that ran its asks — every
/// stage carrying sealed asks that no refusal names — and each arm reads the one row
/// `__temper_ungated_artifact_ask_counts` returns whatever the population (`20261105000000`). So
/// through [`run_composition`] a row exists for every `(stage, position)` [`artifact_ask_traces`]
/// asks for, and reaching here without one is a compiler/executor contradiction.
///
/// **Zero is a real population**: a shape governing nothing in view, or a home unreadable at
/// execution, counts zeros. A defaulted row of zeros for an absent one would read as *"nothing is
/// governed here"* — the exact answer the counts exist to distinguish — so absence fails.
fn required_population<'a>(
    stage: &str,
    position: usize,
    rows: &'a StageIndex<'_>,
) -> ApiResult<&'a PopulationRow> {
    i64::try_from(position)
        .ok()
        .and_then(|p| rows.population(stage, p))
        .ok_or_else(|| {
            opaque(anyhow::anyhow!(
                "compiler/executor contradiction: no population row for ask {position} of stage \
                 `{stage}`"
            ))
        })
}

/// Every population row came from an arm the plan asked for: a sealed ask of a stage no refusal
/// names, once.
///
/// The other half of [`required_population`]'s rule. A row for a position the seal holds no ask
/// at, for a stage that asks nothing, or for a refused stage (whose asks did not run) is a row the
/// plan did not ask for; a second row for one ask is a duplicate. Each is the compiler and the
/// executor disagreeing about the plan, and is failed rather than dropped: a dropped row would
/// leave a disclosure that matched nothing the response could name.
fn every_population_was_asked_for(
    v: &ValidatedComposition,
    by_name: &HashMap<&str, &StageNode>,
    rows: &StageIndex<'_>,
) -> ApiResult<()> {
    let populations = rows.population_rows();
    let mut seen: HashSet<(&str, i64)> = HashSet::with_capacity(populations.len());
    for p in populations {
        let asks = by_name
            .get(p.stage.as_str())
            .map_or(0, |node| v.asks(node.name()).len());
        let sealed = usize::try_from(p.position).is_ok_and(|k| k < asks);
        if !sealed || rows.refusal(&p.stage).is_some() {
            return Err(opaque(anyhow::anyhow!(
                "compiler/executor contradiction: a population row for ask {} of stage `{}` the \
                 plan did not ask for",
                p.position,
                p.stage
            )));
        }
        if !seen.insert((p.stage.as_str(), p.position)) {
            return Err(opaque(anyhow::anyhow!(
                "compiler/executor contradiction: a second population row for ask {} of stage `{}`",
                p.position,
                p.stage
            )));
        }
    }
    Ok(())
}

/// Turn a caller's composition into one this server will run: shape-gate it, embed on its behalf,
/// then seal it.
///
/// ```text
/// deserialize     serde — rejects a malformed body before anything here runs
///   → validate    cheap, pure, no DB — the GATE (⟨3⟩'s expressibility pass AND capability)
///   → embed       only the intentions that need a vector and did not carry one
///   → validate    the same pass again — the SEAL
///   → compile     [`run_composition`]
/// ```
///
/// **The gate is a COST gate and nothing else.** `[decided — 2026-08-13, Pete]` — *"if a
/// composition is structurally invalid then we don't want to pay the onnx cost"*. It never decides
/// what the caller is told: a plan it refuses still falls through to [`validate()`], which is the
/// sole authority on refusals and returns **every** one of them rather than the first, so a plan
/// with two faults is still repaired in one round trip.
///
/// **It was the SHAPE half until 2026-08-28, and widening it is what the embed budget forced.**
/// `MAX_COMPOSITION_INTENTION_BYTES` bounds what this deployment can embed in one request — a fact
/// about the machine, so it is a capability refusal — and a gate blind to capability would have
/// refused an over-budget plan only after paying the ONNX cost the gate exists to avoid. The
/// original decision is unchanged; the set of things that cost something grew.
///
/// So [`validate()`] is evaluated twice. A pure function over a small struct, and the embed can only
/// REMOVE stages from the one check that reads what it writes — so the seal never refuses what the
/// gate admitted. Named so it is not later "discovered" as a defect, and asserted by
/// `the_gate_and_the_seal_agree_across_the_embed`.
///
/// **Parse-don't-validate is our line, not an external law, and this is where we put the seal.**
/// `[2026-08-13]` The alternative was to leave the seal ahead of the embed and hand `compile` a
/// side-channel `BTreeMap<StageName, Vec<f32>>`. It was declined: that is two sources for one
/// fact — the shape spec ⟨7⟩ removed from `compile`'s signature, reintroduced one layer down.
///
/// **`shapes` are the shapes the composition's artifact asks name, loaded before this is called**
/// (spec `2026-10-19-asking-artifacts-by-what-they-are` §4.3): the handler loads them with
/// `shape_loader::load`, and every caller whose plan asks nothing — or whose asks are over the
/// request caps, which [`validate()`] refuses again in the same body — passes
/// [`ShapeContext::empty`]. One [`AskSession`] is begun from them here and held for the gate, the
/// embed and the seal, so the seal re-validates the asks the gate admitted from the gate's memo.
/// A path refusal on a shape enumerates its vocabulary once for the request, to teach it, and
/// every later path refusal on that shape in the request teaches the same.
pub async fn prepare(
    c: Composition,
    shapes: &ShapeContext,
) -> Result<ValidatedComposition, Vec<PlanRefusal>> {
    let mut session = shapes.session();
    let prepared = gate_embed_seal(c, &mut session).await;
    tracing::debug!(
        shapes_walked = session.shapes_walked(),
        asks_answered_again = session.answered_again(),
        vocabularies_enumerated = session.vocabularies_enumerated(),
        "query ask session"
    );
    prepared
}

/// The gate, the embed and the seal, every validation through the one `session` it is handed.
///
/// **It holds no [`ShapeContext`], so it cannot begin a second session**: the gate and the seal
/// share this one by construction, and what the seal reused is readable on it afterwards
/// ([`AskSession::answered_again`]).
async fn gate_embed_seal(
    mut c: Composition,
    session: &mut AskSession<'_>,
) -> Result<ValidatedComposition, Vec<PlanRefusal>> {
    // **The gate is the FULL pass, not the shape half** `[widened — 2026-08-28]`. It was
    // `validate_shape`, which was right while every cost bound was a shape bound; the embed budget
    // is not — what this deployment can embed inside one request is a fact about the machine, so
    // `IntentionBudgetExceeded` lives in capability, and a gate that could not see capability would
    // refuse the over-budget plan only AFTER paying the ONNX cost it exists to avoid.
    //
    // **Safe by MONOTONICITY, not by purity** `[corrected — 2026-08-28, found in review]`. The
    // first version of this comment said `validate` "never reads `intention.embedding` — the only
    // field the embed writes", and the same commit made that false:
    // `capability::validate_intention_budget` counts stages whose `embedding.is_none()`, and is the
    // ONLY read of that field anywhere in temper-core.
    //
    // What holds instead, and holds strictly: the embed only ever sets `embedding` to `Some`, so
    // the embedded set can only SHRINK across it. A plan the gate admits is under the budget, and
    // the seal's count is no larger — so the seal cannot newly refuse. The other direction cannot
    // arise at all: a gate refusal short-circuits before any mutation.
    //
    // `the_gate_and_the_seal_agree_across_the_embed` holds it, over a composition near the cap —
    // its first fixture asked one ten-byte question, so the budget check could not fire and the
    // test certified the invariant its own commit had broken.
    //
    // **One ask session for both passes**, held across the embed: the seal re-reads the asks the
    // gate validated and is answered from the gate's work (see `validate`). The embed writes only
    // `intention.embedding`, never `artifact_filter`, so the seal sees byte-identical asks. An ask
    // whose shape the context does not hold is refused `shape_not_askable` here, at the gate,
    // before any ONNX is paid — never admitted unchecked.
    if validate(&c, session).is_ok() {
        let phase = embed_missing_intentions(&mut c).await;
        tracing::debug!(
            asked = phase.asked,
            budget_windows = phase.budget_windows,
            embedded = phase.embedded,
            "query embed phase"
        );
    }
    validate(&c, session)
}

/// Fill in the vectors the caller could not compute, in place, before the plan is sealed.
///
/// `[replaced — 2026-08-13]` `resolve_embedding` used to sit here. It resolved ONE vector for the
/// whole composition, from `Composition.intention` — the field spec ⟨7⟩ moved onto each stage — and
/// handed it to `compile` as a parameter. Neither end of that survives, so this writes INTO the
/// plan rather than beside it.
///
/// **The attempt is [`embed_query_texts`], not a second one.** `[was the singular — 2026-08-28]`
/// The query has to be embedded by the same plain `embed_text` path the corpus was ingested with,
/// so it lands in the stored chunks' vector space. A second implementation here would be a second
/// answer to *"which space is this vector in"*, and `/api/query` scores would quietly stop being
/// comparable with `/api/search`'s — so the plural is what `/api/search`'s singular now delegates
/// TO, rather than a sibling beside it.
///
/// **One attempt for the whole distinct set, under one budget.** A per-question budget is a bound
/// that grows with the plan, which is not a bound on the request; see [`EmbedPhase`] for the
/// observable that says so and [`embed_query_texts`] for why batching is the free half rather than
/// the property.
///
/// **A failed attempt writes nothing and refuses nothing here.** The stage keeps its `None`, and
/// `compile` renders it as [`temper_core::types::query::RefusalReason::EmbeddingUnavailable`]
/// against that stage — the
/// contract's one runtime refusal, reported where a reader is already looking. That is the split
/// [`QueryEmbedBatch`]'s own doc names: `/api/search` collapses the outcome into a `degraded` boolean
/// because its arms are fixed, and this surface cannot.
///
/// One question that no stage can use is therefore **not** a failed composition: its siblings run,
/// and the refusal is per stage.
async fn embed_missing_intentions(c: &mut Composition) -> EmbedPhase {
    #[cfg(test)]
    EMBED_PHASES_ENTERED.with(|entered| entered.set(entered.get() + 1));
    let queries: Vec<String> = texts_to_embed(c).into_iter().collect();
    let asked = queries.len();
    if asked == 0 {
        return EmbedPhase {
            asked,
            budget_windows: 0,
            embedded: 0,
        };
    }

    // ONE attempt for the whole distinct set, so the phase costs one budget however many questions
    // the plan asks. `embed_query_texts` carries why that is the property and batching is not.
    let vectors: HashMap<String, Vec<f32>> = match embed_query_texts(queries.clone()).await {
        // **A short vector list is a fault, not a partial success** `[added — 2026-08-28, found in
        // review]`. `zip` truncates to the shorter side, so N questions and N-1 vectors would leave
        // the last stages silently un-embedded — correctly refused as `EmbeddingUnavailable`, but
        // with nothing in the logs saying the embedder had answered short. `embed_query_text`, the
        // singular wrapper, already guards exactly this rather than trusting the count; this is the
        // same guard on the plural path. `embed_texts` does not do it today; that is a fact about
        // today's embedder, and the pairing of a question to its vector is not a thing to infer.
        QueryEmbedBatch::Embedded(embeddings) if embeddings.len() == queries.len() => {
            queries.into_iter().zip(embeddings).collect()
        }
        QueryEmbedBatch::Embedded(embeddings) => {
            tracing::error!(
                asked = queries.len(),
                returned = embeddings.len(),
                "server-side query embedding returned fewer vectors than questions; refusing them \
                 all rather than pairing by position"
            );
            HashMap::new()
        }
        QueryEmbedBatch::Unavailable => HashMap::new(),
    };
    let phase = EmbedPhase {
        asked,
        budget_windows: 1,
        embedded: vectors.len(),
    };
    if vectors.is_empty() {
        return phase;
    }

    for node in &mut c.stages {
        let Some(query) = text_to_embed(node).map(str::to_string) else {
            continue;
        };
        let Some(vector) = vectors.get(&query) else {
            continue;
        };
        if let StageNode::Act(inv) = node {
            if let Some(intention) = inv.intention.as_mut() {
                intention.embedding = Some(vector.clone());
            }
        }
    }
    phase
}

#[cfg(test)]
thread_local! {
    /// Every time the embed phase was entered on this thread — what a test reads to see that a
    /// composition the gate refuses pays no ONNX at all.
    static EMBED_PHASES_ENTERED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// What the embed phase of one composition cost, and what it produced.
///
/// **`budget_windows` is the observable the bound is stated in, and it is why this is a return
/// value rather than three tracing fields.** *"The phase is bounded once"* means exactly *"however
/// many questions the plan asks, the phase spends one `query_embed_budget()`"* — a property with no
/// other visible consequence, since a plan that embeds fine and a plan that embeds fine in a tenth
/// of the time are indistinguishable from their answers. A timing assertion would witness speed,
/// and `ceil(N/32)` ORT runs would witness throughput; neither is the bound. This is.
///
/// [`prepare`] records it, so the number is an operational signal as well as a testable one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct EmbedPhase {
    /// Distinct questions the composition needed the server to embed.
    asked: usize,
    /// Budget windows the phase spent. **One, whatever `asked` is** — or zero when there was
    /// nothing to embed, which is not an attempt and must not be counted as one.
    budget_windows: usize,
    /// How many vectors landed. Zero with `budget_windows: 1` is the attempt failing, which every
    /// stage renders as its own `EmbeddingUnavailable`.
    embedded: usize,
}

/// Hydrate the RETURNED stages' rows, one batched read for the whole response.
///
/// Batched across every returned arm at once rather than per arm, because `hit_identities` costs one
/// statement per CALL and the arms are independent — two arms would otherwise be two round trips for
/// no reason. The arms stay separate in the response; only the read is shared.
///
/// **A returned stage that is not `Resources` is not hydrated here** — and as of 2026-08-16 every
/// returned act produces `Resources` (survey was the last non-`Resource` producer, and it now
/// produces resources per the ratified ⟨3⟩ redesign). Region hydration is a declared hole, not a
/// silent one.
///
/// The open tier comes back BESIDE the views rather than merged into them, because `with` is
/// per-arm. `[fixed — 2026-08-09]` Merging it into the shared views filled `open_meta` on every arm
/// as soon as ANY arm asked, so an arm that asked for nothing received `Some({})` — "this resource
/// has no open metadata" where the truth is "you did not ask". That is the exact conflation the
/// sibling test's own doc forbids, and it passed only because that test used a single-arm
/// composition. Found in review.
async fn hydrate(
    pool: &PgPool,
    principal: ProfileId,
    v: &ValidatedComposition,
    rows: &QueryRows,
) -> ApiResult<Hydrated> {
    let mut ids: Vec<ResourceId> = Vec::new();

    for spec in v.returns() {
        for hit in rows.hits_for(spec.stage.as_str()) {
            if hit.kind == "resource" {
                ids.push(ResourceId::from(hit.id));
            }
        }
    }
    ids.sort();
    ids.dedup();
    if ids.is_empty() {
        return Ok(Hydrated::default());
    }

    // A survey can return thousands of resources where most acts return at most fifty.
    let mut tx = begin_planned_per_call(pool).await?;
    let views = readback::hit_identities(&mut *tx, principal, &ids)
        .await
        .map_err(|e| opaque(anyhow::anyhow!(e)))?;

    // ONE statement for the whole response if ANY arm asked — the read is shared, the APPLICATION
    // is not. Its predecessor on the list surface ran a per-view read and a 13-row page cost 28
    // statements, measured; the loop is the defect, not the section.
    let open_meta = if v
        .returns()
        .iter()
        .any(|r| r.with.contains(&ResourceSection::OpenMeta))
    {
        readback::meta_batch(&mut *tx, principal, &ids)
            .await
            .map_err(|e| opaque(anyhow::anyhow!(e)))?
            .into_iter()
            .map(|(id, rb)| (id.uuid(), serde_json::Value::Object(rb.open)))
            .collect()
    } else {
        HashMap::new()
    };
    tx.commit().await?;

    Ok(Hydrated {
        views: views.into_iter().map(|v| (v.id.uuid(), v)).collect(),
        open_meta,
    })
}

/// What the hydrating reads returned, kept SEPARATE so each arm applies only what it asked for.
#[derive(Default)]
struct Hydrated {
    views: HashMap<Uuid, ResourceView>,
    /// Read once for the whole response; applied only to arms whose `with` names `open-meta`.
    /// An id absent here after the read means the resource genuinely has no open properties, which
    /// is an EMPTY tier (`{}`) rather than a missing one.
    open_meta: HashMap<Uuid, serde_json::Value>,
}

/// Build the response from the plan, the rows and the hydrated views. **Pure** — every database
/// question has already been asked, which is what makes the derivations below testable without one.
///
/// A stage without a tally row is a compile/execute contradiction ([`required_tally`]) and fails
/// the response rather than rendering invented numbers for it. So does a stage whose artifact asks
/// ran without a population row for each ([`required_population`]), and a population row no ask
/// accounts for ([`every_population_was_asked_for`]).
fn assemble(
    v: &ValidatedComposition,
    rows: &QueryRows,
    hydrated: &Hydrated,
) -> ApiResult<QueryResponse> {
    let by_name: HashMap<&str, &StageNode> =
        v.ordered().iter().map(|n| (n.name().as_str(), n)).collect();
    // **Built once, here, for the whole response.** Everything below asks for a stage's tally by
    // name — once per stage for the trace, again per input for the input counts, and again for the
    // returned stages — and each of those was a scan over a list as long as the stage count. See
    // [`StageIndex`]: the assembler is linear in stage count because this exists.
    let rows = &rows.index();
    every_population_was_asked_for(v, &by_name, rows)?;

    let returned = v
        .returns()
        .iter()
        .filter_map(|spec| {
            let node = by_name.get(spec.stage.as_str())?;
            Some(
                stage_result(node, v.asks(&spec.stage), spec, rows, hydrated)
                    .map(|r| (spec.stage.clone(), r)),
            )
        })
        .collect::<ApiResult<Vec<_>>>()?
        .into_iter()
        .collect();

    let stages = v
        .ordered()
        .iter()
        .map(|node| stage_trace(node, v.asks(node.name()), rows))
        .collect::<ApiResult<Vec<_>>>()?;

    Ok(QueryResponse {
        returned,
        trace: CompositionTrace { stages },
    })
}

/// What every stage discloses, whether or not its rows come back.
///
/// One computation for both the result and the trace, because the contract requires them to be
/// identical — the trace covers every stage and the results cover only the returned ones, so these
/// are the ONLY facts a reader gets for an intermediate stage. Two computations would eventually
/// disagree, and a caller reading a returned stage's `input_ids` in one place and the trace's in
/// another would have no way to tell which was right.
///
/// **This is where the asymmetry between the two carriers is resolved, and that is why new pair-rule
/// members land here rather than in either caller.** [`stage_trace`] runs for every stage and
/// [`stage_result`] only for the returned ones, so a fact computed in the latter cannot reach the
/// former, and a fact computed in BOTH is two spellings free to disagree. `terms_applied` and
/// `extent` joined for exactly that reason `[2026-08-17]` — they were computed in [`stage_result`],
/// so an intermediate walk disclosed neither the page it ran nor whether that page was truncated.
struct StageNumbers {
    disposition: StageDisposition,
    /// Present iff the stage refused — the ONE construction both the result and the trace carry
    /// (the pair rule), built from the per-stage refusal `compile` recorded.
    refusal: Option<ActRefusal>,
    input_ids: i64,
    input_unusable: i64,
    /// What the stage produced, in ids. Derived from the same tally the disposition below is
    /// derived from — one read, two consumers, so a stage can never report `answered` beside a
    /// zero count.
    produced_ids: i64,
    /// One entry per input. `[widened — 2026-08-14]` was a `relation`/`input_source` pair
    /// describing *the* input; a stage carrying a seed AND a bound has two, and a single relation
    /// filled from whichever came first is half the truth with no marker saying so.
    inputs: Vec<StageInputTrace>,
    /// The page this stage RAN with — the caller's terms clamped to the act's published ceilings by
    /// [`applied_terms`], which is called HERE and nowhere else on this path.
    ///
    /// `[moved here — 2026-08-17]` It was computed inside [`stage_result`], which runs only for the
    /// stages a caller asked to have returned — so an intermediate stage disclosed no page size at
    /// all, and adding a second [`applied_terms`] call inside [`stage_trace`] to fix that would have
    /// been the drift `applied_terms`' own doc refuses: *"Computed twice, they would eventually
    /// differ, and the difference would be a response claiming a page size that did not run."* This
    /// struct is where the asymmetry is already resolved — both carriers reach it through the one
    /// function, exactly as they do for the input numbers and the refusal.
    terms_applied: std::collections::BTreeMap<BoundTerm, i64>,
    /// The count of the stage's unpaged match set (`StageResult.total`), read off its tally.
    total: Option<i64>,
    /// Complete / partial / indeterminate, from the one [`extent_of`] DEFINITION, for the same reason as
    /// [`Self::terms_applied`] beside it: a walk-then-narrow composition truncates at an
    /// INTERMEDIATE stage, and a `Partial` a reader cannot see is a truncation that reaches the
    /// final answer with nothing marking it.
    ///
    /// Reads [`Self::terms_applied`] — a stage is partial iff it filled the page it actually ran,
    /// so deriving the two from separate term maps would let a stage claim `complete` against a
    /// limit the statement never bound.
    extent: Extent,
}

fn stage_numbers(node: &StageNode, rows: &StageIndex<'_>) -> ApiResult<StageNumbers> {
    let name = node.name().as_str();
    let tally = required_tally(name, rows)?;
    let produced = tally.produced;

    let (inputs, input_ids): (Vec<StageInputTrace>, i64) = match node {
        StageNode::Act(inv) => {
            let traced: Vec<StageInputTrace> = inv
                .inputs
                .iter()
                .map(|i| -> ApiResult<StageInputTrace> {
                    Ok(match i {
                        StageInput::Caller { relation, ids } => StageInputTrace {
                            relation: *relation,
                            source: InputSource::Caller,
                            ids: ids.ids.len() as i64,
                        },
                        StageInput::Upstream { relation, stage } => StageInputTrace {
                            relation: *relation,
                            source: InputSource::Upstream {
                                stage: stage.clone(),
                            },
                            // The upstream stage's OWN tally — the count of what it produced is
                            // exactly the count of what this stage was handed. There is no second
                            // question to ask.
                            ids: required_tally(stage.as_str(), rows)?.produced,
                        },
                    })
                })
                .collect::<ApiResult<Vec<_>>>()?;
            let total = traced.iter().map(|t| t.ids).sum();
            (traced, total)
        }
        // A combinator's input is its own inputs' outputs; it declares no relation of its own — so
        // it contributes a total and no per-input entries, exactly as it carried no relation before.
        // Every input's tally is required, as everywhere else: a dropped row would under-count the
        // total silently, and absence is a contradiction, never a zero.
        StageNode::Combine(cn) => {
            let total = cn
                .inputs
                .iter()
                .map(|s| required_tally(s.as_str(), rows).map(|t| t.produced))
                .sum::<ApiResult<i64>>()?;
            (Vec::new(), total)
        }
    };

    // The ONE construction of the refusal both carriers share — built here so `StageResult.refusal`
    // and `StageTrace.refusal` cannot disagree, the same way this struct already shares the input
    // numbers. `compile` recorded the per-stage refusal; this is where it becomes the wire's.
    let refusal = rows.refusal(name).map(|r| ActRefusal {
        reason: r.reason.clone(),
        detail: r.detail.clone(),
    });

    // The one DEFINITION of this stage's page and extent — not one evaluation, and the difference
    // is worth stating because the surrounding docs are easy to misread as the stronger claim.
    // [`stage_result`] and [`stage_trace`] each call [`stage_numbers`], so for a RETURNED stage
    // both lines below run twice. What makes the two copies unable to disagree is that this
    // function is PURE in `(node, rows)`, not that it is called once.
    //
    // That is the same guarantee `applied_terms`' own doc claims — *"The one definition, and it
    // exists because there are two consumers who must not disagree"* — and the same one the
    // pre-existing pair-rule fields (`input_ids`, `input_unusable`, `refusal`) have always had.
    // The property to preserve is therefore purity: if anything here ever consults a clock, an
    // RNG or mutable state, the pair rule breaks while every doc still asserts it holds.
    //
    // The `match` is for the same reason as the refusal above: a combinator admits no terms, so
    // its map is empty rather than defaulted.
    let terms_applied = match node {
        StageNode::Act(inv) => declaration(&inv.act)
            .map(|d| applied_terms(&inv.terms, &d))
            .unwrap_or_default(),
        StageNode::Combine(_) => Default::default(),
    };
    let extent = extent_of(node, rows, tally, &terms_applied);
    // The stage's unpaged match count, as the tally carried it — `None` for every act that does
    // not page a match set, and for a refused stage, whose tally the compiler emitted without one.
    let total = tally.total;

    Ok(StageNumbers {
        // **A refusal outranks the row count, and that ordering is the whole point.** A refused
        // stage's CTE is `WHERE false`, so its tally is `produced = 0` — byte-identical to an honest
        // empty. Reading the tally first would render `embedding_unavailable` as *"asked, nothing
        // matched"*: a rephrase-and-retry suggestion for a question that was never asked.
        disposition: if refusal.is_some() {
            StageDisposition::Refused
        } else if produced > 0 {
            StageDisposition::Answered
        } else {
            StageDisposition::Empty
        },
        refusal,
        input_ids,
        input_unusable: tally.unusable,
        // The same `produced` the disposition above was derived from, now also reaching the wire
        // rather than being spent on one boolean and dropped.
        produced_ids: produced,
        inputs,
        terms_applied,
        extent,
        total,
    })
}

// `input_contributed` used to be derived here — the act-declaration gate, the anchor-input null,
// and the bound-equals-produced arm. Removed by ratification ⟨6⟩/9d `[2026-08-09, Pete]` with the
// field it fed: redundant where filled (the bound arm restated the produced count) and null where
// interesting. Returns with the field when a walk carries its origin.

fn stage_result(
    node: &StageNode,
    asks: &[ValidatedAsk],
    spec: &ReturnSpec,
    rows: &StageIndex<'_>,
    hydrated: &Hydrated,
) -> ApiResult<StageResult> {
    let name = spec.stage.as_str();
    let wants_open_meta = spec.with.contains(&ResourceSection::OpenMeta);
    // `terms_applied` and `extent` are READ off this struct, never recomputed here — see its own
    // doc. Both are duplicated onto the trace under the pair rule, and a second `applied_terms` or
    // `extent_of` call site that agreed today is exactly the drift this file keeps removing.
    let n = stage_numbers(node, rows)?;
    let act = act_of(node);
    let decl = declaration(&act);

    let mut ordered = rows.hits_for(name);
    // **A caller-chosen `asc` is restored here, for this stage only.** `hits_for` sorts every
    // stage by its quantity descending, which is the family's higher-first rule, so an `asc` page
    // would come back reversed. Re-sorted ascending by the same quantity, and STABLY: the SQL's
    // `id ASC` tie order survived the first sort as arrival order and survives this one too.
    // `hits_for` itself is untouched, so no other act's order moves. Read only for an act that
    // declares `accepts_order`; validation refuses an `order` everywhere else.
    if applied_order(node, decl.as_ref()) == SortOrder::Asc {
        ordered.sort_by(|a, b| {
            a.quantity
                .unwrap_or(f64::NEG_INFINITY)
                .total_cmp(&b.quantity.unwrap_or(f64::NEG_INFINITY))
        });
    }
    let hits: Vec<ResourceHit> = ordered
        .into_iter()
        // An id absent from the batch stopped being visible between the two statements — a dropped
        // row, not a fault. Same convention as every other set read in this crate.
        .filter_map(|h| {
            let mut resource = hydrated.views.get(&h.id)?.clone();
            // Applied per ARM, not per response: absent means NOT REQUESTED and `{}` means requested
            // and empty, and both survive the wire. An arm that asked and whose resource has no open
            // properties still gets `{}` — the read returning no row for it is an empty tier.
            if wants_open_meta {
                // **The `unwrap_or_else` arm is defensive and is NOT the source of the `{}`.**
                // `meta_batch` groups the property ROWS it read, so a resource reaches this map
                // whenever it has any property at all — and `create_resource` always writes the
                // managed identity keys, so the open tier arrives as an already-empty `{}` and the
                // default never runs. It is reachable only for a visible resource with zero
                // property rows of any tier, which no write path produces.
                // `[measured — 2026-08-09]` Mutating the default to `Null` survives the whole
                // suite; mutating the WHOLE expression is caught by both open-meta tests. So this
                // is an equivalent mutant, not a coverage gap — do not "close" it with a fixture
                // that cannot reach the branch.
                resource.open_meta = Some(
                    hydrated
                        .open_meta
                        .get(&h.id)
                        .cloned()
                        .unwrap_or_else(|| serde_json::Value::Object(Default::default())),
                );
            }
            Some(ResourceHit {
                resource,
                scoring: Scoring {
                    score_kind: decl.as_ref().and_then(|d| d.score_kind())?,
                    // Absence maps to absence here — the row carried no ordering quantity.
                    // The wire-level rendering of that absence (`0.0` under the deprecated
                    // rendering, with `score_present` stating the fact) is serialization's,
                    // never this seam's.
                    score: h.quantity.map(|q| q as f32),
                    score_present: Some(h.quantity.is_some()),
                },
                // Declared as fillable only by the wide arm, and nothing fills it yet: the
                // fragments collapse to a per-resource score and the argmin that would recover the
                // closest chunk is not emitted. A named remainder — `discloses` says which acts
                // COULD, and this is where the "could" is still not "does".
                located_at: None,
                // **The one place raw `jsonb` becomes the typed contract.** A malformed payload
                // yields an EMPTY list rather than a partial one — `serde_json` fails the whole
                // array if any entry is wrong, and half a provenance trail is worse than none,
                // because the caller cannot tell which half is missing. That is a deliberate
                // trade and its cost is stated: an unparseable `via` is indistinguishable here
                // from a walk that reached nothing, and the fragment is the only writer, so the
                // case means the two have drifted rather than that a caller did anything.
                via: h
                    .via
                    .clone()
                    .and_then(|v| serde_json::from_value::<Vec<ViaEntry>>(v).ok())
                    .unwrap_or_default(),
            })
        })
        .collect();

    let produced = produced_for(&act, hits);
    Ok(StageResult {
        act,
        disposition: n.disposition,
        refusal: n.refusal,
        orders_by: decl.as_ref().and_then(|d| d.orders_by.clone()),
        produced,
        extent: n.extent,
        // Carried only by acts that can produce one WITHOUT a second query: `list-resources-with`,
        // whose tally counts the unpaged match set in the same statement. Every other act returns
        // a page with no count, and its `total` stays absent rather than guessed from the page.
        total: n.total,
        terms_applied: n.terms_applied,
        narrowed_by: narrowed_by(node, asks, rows)?,
        input_ids: n.input_ids,
        input_unusable: n.input_unusable,
        disclosed_regions: disclosed_regions_for(node.name().as_str(), rows),
    })
}

/// The direction a stage's rows run in: the caller's `order` on an act that admits one, `desc`
/// (higher first) otherwise and when none was sent.
fn applied_order(node: &StageNode, decl: Option<&ActDeclaration>) -> SortOrder {
    match node {
        StageNode::Act(inv) if decl.is_some_and(|d| d.accepts_order) => {
            inv.order.unwrap_or_default()
        }
        _ => SortOrder::Desc,
    }
}

/// The output variant the act DECLARES, so the response cannot contradict `ValidationOutcome`'s
/// promise about it.
///
/// `[fixed — 2026-08-09]` This was `StageOutput::Resources` unconditionally, so a region-producing
/// act would have answered `resources` with an empty list — the currency tag saying one thing while
/// the declaration promised another, which is precisely what tagging by currency exists to prevent.
/// Unreachable today because `survey` compiles to the absent placeholder and Postgres errors first,
/// which is why review found it by reading rather than by running.
///
/// **Region hydration is still a hole, and this makes it a LOUD one**: a region stage answers
/// `regions` with no rows rather than `resources` with no rows, so the emptiness is attributable to
/// the missing hydration instead of looking like a currency mismatch.
fn produced_for(act: &ActName, hits: Vec<ResourceHit>) -> StageOutput {
    match declaration(act).and_then(|d| d.produces) {
        Some(temper_core::types::query::IdKind::Region) => StageOutput::Regions { hits: vec![] },
        _ => StageOutput::Resources { hits },
    }
}

/// The regions a stage matched, one entry per REGION rather than per row.
///
/// **One definition, two readers.** `stage_trace` and the `StageResult` construction both call
/// this, so the pair rule holds by construction rather than by discipline — the same shape
/// `applied_terms` uses, and for the reason it states: *"Computed twice, they would eventually
/// differ, and the difference would be a response claiming a page size that did not run."* The
/// function is pure; that purity is the property to preserve if it is ever edited.
///
/// **Why distinct `(region, quantity)` pairs are the matched set exactly.** A survey row projects
/// `region_score AS quantity` (`query_plan.rs`, the `EMIT_SURVEY` arm), so every resource in one
/// region carries that region's score. Collapsing on region id therefore recovers the region set
/// and its scores with no second query and no snapshot skew against the rows beside it.
///
/// Ordered by score descending, matching the act's `orders_by`; `region_id` breaks ties so two
/// identical runs cannot disagree about order. A trace that reorders between runs is not something
/// a reader can diff.
fn disclosed_regions_for(stage: &str, rows: &StageIndex<'_>) -> Vec<RegionDisclosure> {
    let mut seen: BTreeMap<Uuid, f64> = BTreeMap::new();
    // The RAW hit order, not the ranked one: `or_insert` keeps the first score seen for a region,
    // so reading through `hits_for` would silently change which of a region's hits supplies its
    // score. A different answer, and not one this change was asked to make.
    for h in rows.hits().iter().filter(|h| h.stage == stage) {
        if let (Some(region_id), Some(score)) = (h.region, h.quantity) {
            seen.entry(region_id).or_insert(score);
        }
    }
    let mut out: Vec<RegionDisclosure> = seen
        .into_iter()
        .map(|(region_id, region_score)| RegionDisclosure {
            region_id,
            region_score,
        })
        .collect();
    out.sort_by(|a, b| {
        b.region_score
            .partial_cmp(&a.region_score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.region_id.cmp(&b.region_id))
    });
    out
}

fn stage_trace(
    node: &StageNode,
    asks: &[ValidatedAsk],
    rows: &StageIndex<'_>,
) -> ApiResult<StageTrace> {
    let n = stage_numbers(node, rows)?;
    Ok(StageTrace {
        stage: node.name().clone(),
        act: act_of(node),
        combinator: match node {
            StageNode::Act(_) => None,
            StageNode::Combine(c) => Some(c.op),
        },
        disposition: n.disposition,
        refusal: n.refusal,
        inputs: n.inputs,
        input_ids: n.input_ids,
        input_unusable: n.input_unusable,
        produced_ids: n.produced_ids,
        // The pair rule's newest two members, from the same [`stage_numbers`] the refusal and the
        // input counts come from. An intermediate stage ships no rows, so this is the ONLY account
        // of the page it ran and of whether that page was full.
        extent: n.extent,
        terms_applied: n.terms_applied,
        narrowed_by: narrowed_by(node, asks, rows)?,
        disclosed_regions: disclosed_regions_for(node.name().as_str(), rows),
        artifact_asks: artifact_ask_traces(node.name().as_str(), asks, rows)?,
    })
}

/// What each of a stage's artifact asks counted: one entry per sealed ask, in `artifact_filter`
/// order — and none for a refused stage, whose asks did not run.
///
/// **Refused, and nothing wider, is the exemption.** A stage downstream of a refusal ran its asks,
/// and its counts range over the counted set rather than the stage's input, so they are complete
/// and carried. The fact is one the response already holds ([`StageIndex::refusal`]); `compile`
/// arms by the same rule (`query_plan`'s `asks_ran_or_refused`).
///
/// **The asks are the seal's** (`ValidatedComposition::asks`), the same source the statement bound
/// them from, so the shape id and version an entry names are the ones the plan was validated
/// against — never re-read from the caller's `artifact_filter`. The `i`th sealed ask is the
/// filter's `i`th, which is what `position` reports. Each entry's numbers come from its population
/// row, and a missing row fails the response ([`required_population`]).
///
/// Trace only: `find-resources-with` is never returnable, so no `StageResult` carries a copy and
/// the pair rule has nothing to pair.
fn artifact_ask_traces(
    stage: &str,
    asks: &[ValidatedAsk],
    rows: &StageIndex<'_>,
) -> ApiResult<Vec<ArtifactAskTrace>> {
    if rows.refusal(stage).is_some() {
        return Ok(vec![]);
    }
    asks.iter()
        .enumerate()
        .map(|(position, ask)| {
            let row = required_population(stage, position, rows)?;
            Ok(ArtifactAskTrace {
                position,
                shape_id: ask.shape().shape_id,
                shape_version: ask.shape().shape_version,
                in_force: row.in_force_shape_id.zip(row.in_force_shape_version).map(
                    |(id, shape_version)| ShapeSuccessor {
                        shape_id: ShapeId::from(id),
                        shape_version,
                    },
                ),
                population: ArtifactAskPopulation {
                    declared_satisfied: row.declared_satisfied,
                    declared_not_satisfied: row.declared_not_satisfied,
                    declared_not_yet_checked: row.declared_not_yet_checked,
                    matched: row.matched,
                },
            })
        })
        .collect()
}

/// Is there more than you got back?
///
/// `Partial` iff a `limit` was applied and the stage produced exactly that many. **It over-reports
/// at the boundary and never under-reports**, which is the direction that matters: a result set of
/// exactly `limit` rows with nothing beyond it is reported `partial`, and the caller pages once more
/// to find nothing. Claiming `complete` on a truncated set would be a false claim about the corpus.
///
/// `survey` is `Indeterminate`: its funnel width does not select from a set, it PRODUCES one, so
/// there is no "rest" to have more of.
///
/// # It runs for EVERY stage now, and it answers about THAT STAGE's own bound
///
/// `[widened — 2026-08-17]` It was called once, from [`stage_result`], so only a returned stage had
/// an extent. It is called once from [`stage_numbers`] instead, which every stage passes through.
///
/// **A combinator therefore reports `Complete`, and that means "I dropped nothing", not "the corpus
/// behind my arms is exhausted".** A combinator applies no bound of its own — its `terms_applied` is
/// empty by construction — so there is no limit here for its output to have filled. Propagating an
/// arm's `Partial` up through the combinator was considered and NOT built: it would make one stage's
/// extent a claim about a different stage's bound, where every other field on this trace is a fact
/// about the stage carrying it. The recourse is exact rather than absent — each arm is a stage, so
/// each arm now carries its own extent in the same trace, which is the disclosure a reader needs to
/// see that an `intersect` was computed against a truncated walk.
fn extent_of(
    node: &StageNode,
    rows: &StageIndex<'_>,
    tally: &TallyRow,
    terms: &std::collections::BTreeMap<BoundTerm, i64>,
) -> Extent {
    // **A refused stage never consulted the corpus, so it cannot report completeness over it.**
    // `[fixed — 2026-08-09]` It fell through to `complete` — no rows, no limit matched — which is
    // the same false claim as `complete` over a truncated set, and this function's own doc already
    // refuses that one. `disposition` disambiguates it only for a reader who checks both fields,
    // and the whole ordering rule elsewhere in this file exists so nobody has to. Found in review.
    if rows.refusal(node.name().as_str()).is_some() {
        return Extent::Indeterminate {
            reason: "the stage refused, so nothing was asked of the corpus and there is no \
                     remainder to report"
                .to_string(),
        };
    }
    // **Unreachable through `validate`, and kept anyway** — the same status
    // `query_plan.rs`'s `_` arm carries, said here too because a fact documented in one file and
    // silent in another teaches the next reader that only one of them is unreachable.
    // `[CORRECTED — 2026-08-17]` **This arm is REACHABLE, and the paragraph that stood here said
    // the opposite.** It read: *"`[since 2026-08-12]` `survey` left `CALLABLE_FRAGMENTS`, so
    // `validate` refuses it as `NotSeparablyReachable` and no `ValidatedComposition` can carry a
    // `survey` stage to this function."* That stopped being true on 2026-08-16: `("query_survey",
    // "__temper_ungated_survey")` is an entry in `CALLABLE_FRAGMENTS`
    // (`temper_core::types::query::validate`), `Survey` declares `build_state: Served` with
    // `served_by: Some("query_survey")`, and `query_plan.rs` carries a live `Some(EMIT_SURVEY)`
    // emit arm.
    //
    // The correction is recorded rather than quietly applied because the stale claim was
    // load-bearing twice over. It justified the arm's own existence, and it justified the
    // *absence of a test* for it — and this change widened `extent_of` to run for EVERY stage
    // (see below), which enlarges the set of compositions that reach here. A dead arm nobody
    // tests and a live arm nobody tests are different facts, and only the second is a gap.
    //
    // The arm itself is unchanged and still correct on the merits: a funnel PRODUCES its candidate
    // set rather than selecting from one, so there is no remainder to report and the fallback below
    // would otherwise answer `complete` over a corpus survey never counted.
    //
    // **STILL NOTHING TESTS THIS ARM**, and that is now a real coverage gap rather than a note
    // about dead code. `a_refused_stage_reports_an_indeterminate_extent_rather_than_complete` is
    // the only test in this file reaching `Extent::Indeterminate`, and it drives a
    // `find-about-anywhere` stage carrying an `EmbeddingUnavailable` refusal — the REFUSAL arm
    // above, never this one.
    if act_of(node) == ActName::Survey {
        return Extent::Indeterminate {
            reason:
                "a region funnel produces its candidate set rather than selecting from one, so \
                     there is no remainder to report"
                    .to_string(),
        };
    }
    // Read off the tally [`stage_numbers`] already required — one lookup serves the produced
    // count, the unusable count and this extent, so there is no second place to default a missing
    // row into a number.
    let produced = tally.produced;
    // **Exact where the stage counted its match set.** `[added — 2026-11-14]` The rule below reads
    // a full page as `partial`, which is false when exactly `limit` rows match and reads `limit 0`
    // as `partial` over nothing — and beside a `total` on the same stage the response would
    // contradict itself (`total: 50`, 50 rows, `partial`). So a stage carrying a total answers from
    // it: something lies beyond this page iff `offset + produced < total`. Only
    // `list-resources-with` fills `total`, so no other act's extent moves.
    if let Some(total) = tally.total {
        let offset = terms.get(&BoundTerm::Offset).copied().unwrap_or(0);
        return if offset.saturating_add(produced) < total {
            Extent::Partial
        } else {
            Extent::Complete
        };
    }
    match terms.get(&BoundTerm::Limit) {
        Some(limit) if produced >= *limit => Extent::Partial,
        _ => Extent::Complete,
    }
}

/// The filters this stage applied, echoed back.
///
/// Counts are absent, never zero: `admitted`/`excluded` ride only where an act computes them for
/// free, and none does — the fragments apply their filters inside a single scan and do not count
/// what they dropped. Requiring them would reintroduce the second query `Extent` exists to avoid.
/// `[widened — 2026-08-14]` **This reported `doc_type` and nothing else, because `doc_type` was the
/// only narrowing anything applied.** The other six were refused at validation, so a stage carrying
/// one never ran and had nothing to disclose. `find-resources-with` applies all EIGHT
/// `[widened again — 2026-08-15, the open-key slot]`, and a
/// disclosure that named one of them would be worse than none: a caller reading
/// `narrowed_by: [doc_type]` on a stage that also narrowed by stage, owner and three tags would
/// conclude those had not been applied.
///
/// **Where this surfaces is the point.** A selection stage is refused in `returns`
/// (`StageNotReturnable`), so its `StageResult` never exists — but `stage_trace` builds a
/// `StageTrace` for EVERY stage, returned or not, and that is where a composition's intermediate
/// work is legible. Without this, the one act whose entire output is a narrowing would be the one
/// act whose narrowing the trace could not describe.
///
/// Counts stay absent rather than zero: no fragment computes what it dropped, and requiring it would
/// reintroduce the second query `Extent` exists to avoid.
/// What a `difference` removed, and which stage removed it.
///
/// **The excluded count is `|minuend| − |result|`, never `|subtrahend|`.** The subtrahend counts
/// rows that were never in the minuend to begin with, so reporting it would over-state the removal
/// by exactly the arms' non-overlap — a disclosure that is wrong in the flattering direction, since
/// it makes a subtraction look more consequential than it was. The set identity
/// `|A − B| = |A| − |A ∩ B|` is what makes the honest number derivable, and both terms of it are
/// already tallied.
///
/// Counts ride here because [`NarrowedBy`]'s rule is that they are carried "ONLY where the act
/// computes them for free", and two tallies in hand IS free — this is the contract's first
/// narrowing that can honour that clause rather than skip it.
///
/// Returns nothing for a stage that refused: its tally is a `WHERE false` zero, byte-identical to
/// an honest empty, so `excluded` would read as *"it removed all of them"* for a subtraction that
/// never ran. The refusal is the disclosure in that case.
fn subtraction_disclosure(cn: &CombineNode, rows: &StageIndex<'_>) -> ApiResult<Vec<NarrowedBy>> {
    if !cn.op.is_ordered() || rows.refusal(cn.name.as_str()).is_some() {
        return Ok(vec![]);
    }
    let (Some(minuend), Some(subtrahend)) = (cn.inputs.first(), cn.inputs.get(1)) else {
        return Ok(vec![]);
    };
    let survived = required_tally(cn.name.as_str(), rows)?.produced;
    let removed = required_tally(minuend.as_str(), rows)?.produced - survived;
    Ok(vec![NarrowedBy {
        key: "subtracted".to_string(),
        value: subtrahend.as_str().to_string(),
        admitted: Some(survived),
        excluded: Some(removed),
    }])
}

fn narrowed_by(
    node: &StageNode,
    asks: &[ValidatedAsk],
    rows: &StageIndex<'_>,
) -> ApiResult<Vec<NarrowedBy>> {
    let inv = match node {
        StageNode::Act(inv) => inv,
        // **A combinator discloses a narrowing only when it NARROWS, and only one of them does.**
        // `union` adds and `intersect` is symmetric — for both, the arms are interchangeable and
        // their tallies already tell a reader everything, so an entry here would be noise at best
        // and, for `union`, a disclosure claiming the opposite of what happened.
        //
        // `difference` is the one combinator whose arms are not interchangeable, and the trace
        // could not tell them apart: a combinator contributes no per-input entries, only a summed
        // `input_ids`, so `a − b` and `b − a` produced identical traces. That is the half of
        // `composition-is-legible` — *"what narrowed what"* — that a symmetric disclosure cannot
        // carry.
        StageNode::Combine(cn) => return subtraction_disclosure(cn, rows),
    };
    let entry = |key: String, value: String| NarrowedBy {
        key,
        value,
        admitted: None,
        excluded: None,
    };

    // **The edge filter is echoed too, and it did not used to be** `[fixed — 2026-08-14, found in
    // review]`. This function returned early unless a `resource_filter` was present, so a walk
    // narrowed to `edge_kinds: [contains]` came back with a smaller result set and nothing in the
    // response saying which narrowing produced it.
    //
    // That is the exact MIRROR of the defect the "narrowings this door declares but does not apply"
    // block in `capability.rs` was written for: there a filter was echoed and not applied, here it
    // was applied and not echoed. Both leave a caller unable to reconcile the rows with the
    // question, and the second is the one that survives every refusal test — the answer is correct,
    // only the disclosure is missing.
    //
    // It became reachable in this same change: the unconditional `edge_filter` refusal retired when
    // `follow-from` gained a fragment that binds `p_edge_kinds`/`p_labels`, so before that no stage
    // carrying one ever ran.
    let mut out: Vec<NarrowedBy> = inv
        .edge_filter
        .iter()
        .flat_map(|e| {
            e.edge_kinds
                .iter()
                // The WIRE spelling, via serde — `format!("{k:?}").to_lowercase()` yields
                // `leadsto` where the contract says `leads_to`, and a disclosure that echoes a
                // value the caller cannot have sent is worse than a missing one.
                .map(|k| {
                    entry(
                        "edge_kind".to_string(),
                        serde_json::to_string(k)
                            .map(|s| s.trim_matches('"').to_string())
                            .unwrap_or_default(),
                    )
                })
                .chain(
                    e.labels
                        .iter()
                        .map(|l| entry("edge_label".to_string(), l.clone())),
                )
                // **The third axis is echoed for the same reason the first two are**
                // `[2026-08-15]`. An edge property predicate excludes HOPS, so a walk carrying one
                // returns a smaller set of nodes; leaving it out would recreate the
                // applied-but-not-echoed defect this block was written for, one axis over — and
                // recreate it silently, because every refusal test stays green when the answer is
                // correct and only the disclosure is missing.
                //
                // The value is the KEY, not the whole predicate. A caller reading the trace needs
                // to reconcile the rows with the question they asked, and the operator is in the
                // request they still hold; rendering `values` here would put caller-supplied JSON
                // of arbitrary size into every response's disclosure.
                .chain(
                    e.properties
                        .iter()
                        .map(|p| entry("edge_property".to_string(), p.key.clone())),
                )
        })
        .collect();

    // **The artifact filter is echoed, one entry per ask, naming the shape it asked.** It narrows
    // the selection's set as the resource filter does, so leaving it out would be the
    // applied-but-not-echoed defect this function exists against. Read from the seal (`asks`, the
    // stage's `ValidatedComposition::asks`), the one source the statement also binds from. The
    // value is the shape's id and nothing of the ask's predicates, for the reason the property
    // echoes give: the caller holds its own ask, and its values are caller JSON of arbitrary size.
    out.extend(asks.iter().map(|ask| {
        entry(
            "artifact_shape".to_string(),
            ask.shape().shape_id.to_string(),
        )
    }));

    let Some(f) = &inv.resource_filter else {
        return Ok(out);
    };

    // One entry PER VALUE for the repeated fields, which is the shape the incumbent `doc_type` loop
    // already had. A comma-joined single entry would be shorter and would make `a,b` — one tag
    // containing a comma — indistinguishable from two tags.
    out.extend(
        f.doc_type
            .iter()
            .map(|v| entry("doc_type".to_string(), v.clone()))
            .chain(f.tags.iter().map(|v| entry("tags".to_string(), v.clone())))
            // The facet's own key rides in the disclosure key, so `facet:domain = search` says which
            // facet was narrowed on rather than just that one was.
            .chain(
                f.facets
                    .iter()
                    .map(|p| entry(format!("facet:{}", p.key), p.value.clone())),
            )
            // **The open-key slot is echoed for the same reason every other field is**
            // `[2026-08-15]`. It narrows the returned SET, so leaving it out recreates the
            // applied-but-not-echoed defect this block was written for — and recreates it
            // silently, because every refusal test stays green when the answer is correct and only
            // the disclosure is missing. It is the field most exposed to that, since it is the one
            // whose key the caller invents: a reader who cannot see `derived_from` in the trace
            // has no way to tell a predicate that ran from one that was dropped.
            //
            // The value is the KEY, not the whole predicate — the same call the edge sibling
            // makes, for the same two reasons. The operator is in the request the caller still
            // holds, and rendering `values` would put caller-supplied JSON of arbitrary size into
            // every response's disclosure.
            .chain(
                f.properties
                    .iter()
                    .map(|p| entry("property".to_string(), p.key.clone())),
            ),
    );
    for (key, value) in [
        ("stage", f.stage.as_ref()),
        ("status", f.status.as_ref()),
        ("owner", f.owner.as_ref()),
        ("title_contains", f.title_contains.as_ref()),
    ] {
        if let Some(v) = value {
            out.push(entry(key.to_string(), v.clone()));
        }
    }
    // Each end of a time range is echoed under its own key, so `created_from` and `created_until`
    // say which end was bounded. The value is the end as RFC 3339 UTC at the store's precision,
    // the form it was applied in.
    for (field, range) in [("created", &f.created), ("updated", &f.updated)] {
        let Some(r) = range.as_ref().map(|r| r.at_store_precision()) else {
            continue;
        };
        for (end, t) in [("from", r.from), ("until", r.until)] {
            if let Some(t) = t {
                out.push(entry(format!("{field}_{end}"), t.to_rfc3339()));
            }
        }
    }
    Ok(out)
}

fn act_of(node: &StageNode) -> ActName {
    match node {
        StageNode::Act(inv) => inv.act.clone(),
        // A combinator runs no act, so the trace names the combinator itself, through `ActName`'s
        // open arm. It once named `Admit` here, the declared anti-act, so a reader of `act` saw the
        // anti-act as the thing that answered. The typed handle is `StageTrace::combinator`.
        StageNode::Combine(c) => ActName::Other(combinator_wire_name(c.op)),
    }
}

/// The combinator's own wire spelling (`union`, `intersect`, `difference`), read from its serde
/// form so the trace can never name it by a spelling the request does not accept.
fn combinator_wire_name(op: CombineOp) -> String {
    match serde_json::to_value(op) {
        Ok(serde_json::Value::String(name)) => name,
        // A unit variant under `rename_all` always serializes to a string; anything else is a
        // change to `CombineOp`'s serde shape, which `a_combinator_stage_names_its_combinator_never_admit`
        // catches.
        other => format!("{other:?}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use temper_core::types::query::{
        ActInvocation, CombineNode, CombineOp, Intention, OutcomeDeclaration, RefusalReason,
        ResourceFilter, ReturnSpec, StageName, StageRelation,
    };
    use temper_substrate::readback::query_exec::{HitRow, TallyRow};
    // Reached only by the tests below: `wants_a_vector` and the embed-set predicates moved into
    // temper-core `[2026-08-28]` so the capability pass could bound the SAME set the embedder
    // builds, and their coverage moved with neither — these still assert against the registry.
    use std::collections::BTreeSet;
    use temper_core::types::query::{emitted_fragment_for, wants_a_vector};
    use temper_substrate::readback::query_plan::EMIT_FIND_WIDE;

    fn name(s: &str) -> StageName {
        StageName::parse(s).unwrap()
    }

    /// A minimal legal act node, carrying a question because a find act is refused without one.
    ///
    /// **The query text is arbitrary here and is allowed to be**, which is worth saying out loud
    /// given how this module got its `intention: None`. Every test below hand-builds its
    /// [`QueryRows`] and asserts on `assemble`'s derivations; none compiles SQL and none consults a
    /// corpus, so nothing can read this string. A test where the text IS load-bearing belongs in
    /// `query_run_composition_test.rs`, against a real database that can disagree with it.
    ///
    /// `[2026-08-13]` The per-stage move left this helper at `intention: None`, and eleven of this
    /// module's twelve tests panicked in `plan`'s `validate` — caught by running `--lib`, which the
    /// hand-off's verified baseline did not include. Compile-clean, clippy-clean, and red.
    /// **An APPLIED edge filter is echoed, and the echo uses the wire spelling.**
    ///
    /// `[added — 2026-08-14, with the fix it witnesses]` `narrowed_by` returned early unless a
    /// `resource_filter` was present, so a walk narrowed by `edge_kinds` came back smaller with
    /// nothing recording why. The mirror of the defect `capability.rs`'s "declared but not applied"
    /// block exists for — and the harder one to notice, because the ANSWER is correct and only the
    /// disclosure is missing, so every refusal test stays green.
    ///
    /// The spelling half is asserted separately because it fails silently in the other direction: a
    /// `{:?}` of `EdgeKind::LeadsTo` is `LeadsTo`, and lowercased it is `leadsto` — a value no
    /// caller could have sent, echoed back as though they had.
    #[test]
    fn an_applied_edge_filter_is_echoed_in_the_narrowing_disclosure() {
        use temper_core::types::graph::EdgeKind;
        use temper_core::types::query::{EdgeFilter, PropertyOp, PropertyPredicate};

        let mut node = act_node("near", ActName::FollowFrom, None);
        if let StageNode::Act(a) = &mut node {
            a.edge_filter = Some(EdgeFilter {
                edge_kinds: vec![EdgeKind::LeadsTo, EdgeKind::Contains],
                labels: vec!["cites".to_string()],
                properties: vec![PropertyPredicate {
                    key: "confidence".to_string(),
                    op: PropertyOp::HasKey,
                }],
            });
        }

        let disclosed = narrowed_by(&node, &[], &no_rows().index())
            .expect("an act stage's narrowing reads no tallies");
        let pairs: Vec<(&str, &str)> = disclosed
            .iter()
            .map(|n| (n.key.as_str(), n.value.as_str()))
            .collect();

        assert!(
            pairs.contains(&("edge_kind", "leads_to")),
            "the WIRE spelling, not the Rust variant name; got {pairs:?}"
        );
        assert!(
            pairs.contains(&("edge_kind", "contains")),
            "one entry per value, not a comma-joined one; got {pairs:?}"
        );
        assert!(
            pairs.contains(&("edge_label", "cites")),
            "the label axis is disclosed too; got {pairs:?}"
        );
        // The third axis, and it is disclosed by KEY rather than by whole predicate: the caller
        // still holds the operator, and rendering `values` would put arbitrary caller JSON into
        // every response.
        assert!(
            pairs.contains(&("edge_property", "confidence")),
            "an applied edge property predicate is echoed, or the walk returns fewer nodes with \
             nothing saying why; got {pairs:?}"
        );
        assert_eq!(
            disclosed.len(),
            4,
            "two kinds, one label and one property key, and nothing invented; got {pairs:?}"
        );
    }

    /// A stage with neither filter discloses nothing — an empty list, not an entry saying so.
    #[test]
    fn a_stage_that_narrowed_by_nothing_discloses_an_empty_list() {
        let node = act_node("hits", ActName::FindExact, None);
        assert!(narrowed_by(&node, &[], &no_rows().index())
            .expect("an act stage's narrowing reads no tallies")
            .is_empty());
    }

    fn act_node(n: &str, act: ActName, input: Option<StageInput>) -> StageNode {
        StageNode::Act(ActInvocation {
            order: None,
            name: name(n),
            act,
            intention: Some(Intention {
                query: "a question this test never reads".to_string(),
                embedding: None,
            }),
            inputs: input.into_iter().collect(),
            terms: Default::default(),
            resource_filter: None,
            edge_filter: None,
            properties: vec![],
            artifact_filter: vec![],
        })
    }

    fn plan(stages: Vec<StageNode>, returns: Vec<&str>) -> ValidatedComposition {
        let c = Composition {
            outcome: OutcomeDeclaration {
                returns: returns
                    .into_iter()
                    .map(|s| ReturnSpec {
                        stage: name(s),
                        with: vec![],
                    })
                    .collect(),
            },
            stages,
        };
        validate(&c, &mut ShapeContext::empty().session()).expect("plan is valid")
    }

    /// A find-about stage asking a specific question — the act the server embeds for.
    fn find_about(n: &str, query: &str) -> StageNode {
        let mut node = act_node(n, ActName::FindAboutAnywhere, None);
        if let StageNode::Act(a) = &mut node {
            a.intention = Some(Intention {
                query: query.to_string(),
                embedding: None,
            });
        }
        node
    }

    fn composition(stages: Vec<StageNode>) -> Composition {
        let returns = stages
            .iter()
            .map(|n| ReturnSpec {
                stage: n.name().clone(),
                with: vec![],
            })
            .collect();
        Composition {
            outcome: OutcomeDeclaration { returns },
            stages,
        }
    }

    /// **A `find-exact` stage is never embedded for**, because nothing would bind the vector.
    ///
    /// Paying ONNX for a composition that binds no vector spends the budget for a value nothing
    /// reads — and worse, a failure then *refuses nothing*, having spent it. This is the cheap,
    /// model-free witness for that property; no test that actually runs the embedder can show that
    /// a call did **not** happen.
    #[test]
    fn a_find_exact_stage_is_never_embedded_for_because_nothing_would_bind_the_vector() {
        assert_eq!(
            text_to_embed(&act_node("hits", ActName::FindExact, None)),
            None
        );
        assert!(texts_to_embed(&composition(vec![act_node(
            "hits",
            ActName::FindExact,
            None
        )]))
        .is_empty());
    }

    /// A caller who computed its own vector is not made to pay for a second one.
    #[test]
    fn a_vector_the_caller_supplied_is_never_recomputed() {
        let mut node = find_about("hits", "kestrel");
        if let StageNode::Act(a) = &mut node {
            a.intention.as_mut().unwrap().embedding = Some(vec![0.5; 768]);
        }
        assert_eq!(text_to_embed(&node), None);
    }

    /// **An empty question is not an embedding attempt** — `[widened — 2026-08-09]`, `shape.rs`.
    ///
    /// Embedding it and failing tells the caller `embedding_unavailable`: a server fault, for a
    /// question they never asked. Through [`prepare`] the shape pass refuses this plan and no embed
    /// runs at all; this asserts the function's own contract, so the property does not depend on
    /// every future caller remembering to gate.
    #[test]
    fn a_whitespace_only_question_is_not_an_embedding_attempt() {
        assert_eq!(text_to_embed(&find_about("hits", "   \t ")), None);
        assert_eq!(text_to_embed(&find_about("hits", "")), None);
    }

    /// **Once per distinct question, not once per stage.** Two stages naming the same string must
    /// not pay ONNX twice — and must not be able to receive two DIFFERENT vectors for one question,
    /// which is the property the retired envelope placement was protecting and the one thing
    /// per-stage intentions could plausibly have cost.
    #[test]
    fn two_stages_asking_the_same_question_are_embedded_once() {
        let texts = texts_to_embed(&composition(vec![
            find_about("a", "kestrel"),
            find_about("b", "kestrel"),
        ]));
        assert_eq!(texts.len(), 1, "one question, one embed: {texts:?}");
    }

    /// The whole point of the move: two stages, two questions, two vectors.
    #[test]
    fn two_stages_asking_different_questions_are_embedded_separately() {
        let texts = texts_to_embed(&composition(vec![
            find_about("a", "kestrel"),
            find_about("b", "sourdough"),
        ]));
        assert_eq!(texts.len(), 2, "got: {texts:?}");
    }

    /// Whitespace is not part of a question. Matches `substrate_read::embed_query_if_missing`,
    /// which trims before it embeds — two vectors for one string would otherwise be reachable by
    /// nothing more than a stray space.
    #[test]
    fn questions_differing_only_in_surrounding_whitespace_are_one_question() {
        let texts = texts_to_embed(&composition(vec![
            find_about("a", "kestrel"),
            find_about("b", "  kestrel\n"),
        ]));
        assert_eq!(texts, BTreeSet::from(["kestrel".to_string()]));
    }

    /// **The shape gate never decides what the caller is told.** A plan that is both inexpressible
    /// AND asks for something this server has not built comes back with BOTH refusals, because
    /// [`validate()`] runs whatever the gate concluded — the gate's only job is to keep an
    /// inexpressible plan from paying ONNX.
    #[tokio::test]
    async fn a_shape_refusal_does_not_cost_the_caller_the_rest_of_its_refusals() {
        // `find-about-anywhere` with no intention: one shape refusal (`MissingIntention`). Asking
        // the `body` section back, which this door does not hydrate: one capability refusal
        // (`SectionNotAvailable`). The act takes no bound, so the shape pass raises exactly one
        // thing here and the capability refusal can only arrive from the capability pass.
        let mut node = act_node("hits", ActName::FindAboutAnywhere, None);
        if let StageNode::Act(a) = &mut node {
            a.intention = None;
        }
        let c = Composition {
            outcome: OutcomeDeclaration {
                returns: vec![ReturnSpec {
                    stage: name("hits"),
                    with: vec![ResourceSection::Body],
                }],
            },
            stages: vec![node],
        };

        let refusals = prepare(c, &ShapeContext::empty())
            .await
            .expect_err("the plan is refused");
        assert!(
            refusals
                .iter()
                .any(|r| r.reason == RefusalReason::MissingIntention),
            "the shape refusal: {refusals:?}"
        );
        assert!(
            refusals
                .iter()
                .any(|r| r.reason == RefusalReason::SectionNotAvailable),
            "every refusal in one round trip, not just the one the gate saw — the capability \
             refusal must survive the shape refusal: {refusals:?}"
        );
    }

    /// No rows at all — for the act-stage disclosure tests, whose narrowings are read off the
    /// invocation and never off a tally.
    fn no_rows() -> QueryRows {
        QueryRows {
            populations: vec![],
            hits: vec![],
            tallies: vec![],
            refusals: vec![],
        }
    }

    fn tally(stage: &str, produced: i64, unusable: i64) -> TallyRow {
        TallyRow {
            stage: stage.to_string(),
            produced,
            unusable,
            total: None,
        }
    }

    fn hit(stage: &str, id: Uuid, q: f64) -> HitRow {
        HitRow {
            stage: stage.to_string(),
            id,
            kind: "resource".to_string(),
            quantity: Some(q),
            via: None,
            region: None,
        }
    }

    /// A `survey` row: the region it came from, carrying that region's `region_score` as its
    /// quantity — which is what the fragment projects, and why distinct `(region, quantity)` pairs
    /// are the matched region set rather than an approximation of it.
    fn hit_in_region(stage: &str, id: Uuid, region: Uuid, q: f64) -> HitRow {
        HitRow {
            region: Some(region),
            ..hit(stage, id, q)
        }
    }

    /// **`terms_applied` reports the APPLIED page, and the applied page is the clamped one.**
    ///
    /// [`applied_terms`] exists so the statement and the response cannot claim different page sizes
    /// — `paging_for` reads it to BIND and this module reads it to REPORT. Only the binding consumer
    /// had a test: the assembler could have echoed the request unclamped, or reported nothing at
    /// all, and every test stayed green. Mutation-probed both ways.
    ///
    /// `find-exact` publishes `limit: 50` and no `offset` ceiling, so one term is clamped and the
    /// other passes through — which is what distinguishes "clamps" from "returns a constant".
    #[test]
    fn the_page_a_stage_reports_is_the_clamped_one_the_statement_actually_ran() {
        let asked =
            std::collections::BTreeMap::from([(BoundTerm::Limit, 999), (BoundTerm::Offset, 5)]);
        let mut node = act_node("hits", ActName::FindExact, None);
        if let StageNode::Act(a) = &mut node {
            a.terms = asked.clone();
        }
        let v = plan(vec![node], vec!["hits"]);
        let rows = QueryRows {
            populations: vec![],
            hits: vec![],
            tallies: vec![tally("hits", 0, 0)],
            refusals: vec![],
        };

        let r = assemble(&v, &rows, &Hydrated::default())
            .expect("every stage in the plan has a tally row");
        let applied = &r.returned[&name("hits")].terms_applied;

        assert_eq!(
            applied.get(&BoundTerm::Limit),
            Some(&50),
            "the ceiling find-exact publishes, not the 999 the caller asked for"
        );
        assert_eq!(
            applied.get(&BoundTerm::Offset),
            Some(&5),
            "a term below any ceiling passes through unchanged"
        );
        assert_ne!(
            *applied, asked,
            "reporting the request back would make `terms_applied` an echo rather than a disclosure"
        );
    }

    /// **The page an INTERMEDIATE stage ran with, and whether it filled it.**
    ///
    /// `[added — 2026-08-17, with the fields it witnesses]` [`StageResult`] was the only carrier of
    /// `terms_applied` and `extent`, and it exists only for the stages `returns` names. So in a
    /// walk-then-narrow composition the truncation happens at the WALK — clamped to `follow-from`'s
    /// published ceiling of 50 — and nothing in the response disclosed either the page it ran or
    /// that the page was full. The narrowing beside it is then computed against a silently cut-off
    /// set, and the final answer is plausible, well-formed and wrong.
    ///
    /// **The walk is deliberately NOT returned.** Returned, it would carry both facts on its
    /// `StageResult` and this test would pass against the very defect it exists for.
    #[test]
    fn an_intermediate_stages_trace_reports_the_page_it_ran_and_that_the_page_was_truncated() {
        let mut walk = act_node(
            "near",
            ActName::FollowFrom,
            Some(StageInput::Upstream {
                relation: StageRelation::Seed,
                stage: name("seeds"),
            }),
        );
        if let StageNode::Act(a) = &mut walk {
            // A walk asks the corpus nothing — `ActInvocation::intention` names `follow-from` among
            // the acts that carry none.
            a.intention = None;
            a.terms = std::collections::BTreeMap::from([(BoundTerm::Limit, 999)]);
        }
        let v = plan(
            vec![act_node("seeds", ActName::FindExact, None), walk],
            vec!["seeds"],
        );
        let rows = QueryRows {
            populations: vec![],
            hits: vec![],
            // The walk filled its clamped page exactly, which is the truncation being disclosed.
            tallies: vec![tally("seeds", 2, 0), tally("near", 50, 0)],
            refusals: vec![],
        };

        let r = assemble(&v, &rows, &Hydrated::default())
            .expect("every stage in the plan has a tally row");
        assert!(
            !r.returned.contains_key(&name("near")),
            "the walk must be an intermediate, or this test cannot witness the defect"
        );
        let traced = r
            .trace
            .stages
            .iter()
            .find(|s| s.stage == name("near"))
            .expect("every stage is traced, returned or not");

        assert_eq!(
            traced.terms_applied.get(&BoundTerm::Limit),
            Some(&50),
            "follow-from publishes a ceiling of 50, so the 999 the caller asked for is not the page \
             the statement ran"
        );
        assert_eq!(
            traced.extent,
            Extent::Partial,
            "a page filled to its applied limit may have more behind it — and a downstream stage \
             narrowing against it is narrowing a truncated set"
        );
    }

    /// **The pair rule for the two newest members**, on a stage that has both carriers.
    ///
    /// One [`applied_terms`] call and one [`extent_of`] call reach the result and the trace through
    /// [`stage_numbers`]. Two call sites would agree today and drift later, and a reader holding a
    /// result claiming one page and a trace claiming another has no way to tell which ran.
    ///
    /// The clamped-value assertions at the end are what stop this passing on two empty maps and two
    /// `Complete`s, which is how an equality test of this shape goes vacuous.
    #[test]
    fn a_returned_stages_trace_and_result_report_the_same_page_and_the_same_extent() {
        let mut node = act_node("hits", ActName::FindExact, None);
        if let StageNode::Act(a) = &mut node {
            a.terms = std::collections::BTreeMap::from([(BoundTerm::Limit, 999)]);
        }
        let v = plan(vec![node], vec!["hits"]);
        let rows = QueryRows {
            populations: vec![],
            hits: vec![],
            tallies: vec![tally("hits", 50, 0)],
            refusals: vec![],
        };

        let r = assemble(&v, &rows, &Hydrated::default())
            .expect("every stage in the plan has a tally row");
        let result = &r.returned[&name("hits")];
        let traced = r
            .trace
            .stages
            .iter()
            .find(|s| s.stage == name("hits"))
            .expect("the returned stage is traced too");

        assert_eq!(
            traced.terms_applied, result.terms_applied,
            "the trace and the result must not disagree about the page that ran"
        );
        assert_eq!(
            traced.extent, result.extent,
            "nor about whether that page was truncated"
        );
        assert_eq!(
            traced.terms_applied.get(&BoundTerm::Limit),
            Some(&50),
            "and the shared value is the CLAMPED one — find-exact publishes 50"
        );
        assert_eq!(
            traced.extent,
            Extent::Partial,
            "with a full page, so the equality above is not two `Complete`s agreeing by default"
        );
    }

    #[test]
    fn every_returned_stage_is_keyed_by_its_own_name_and_every_stage_is_traced() {
        // The trace covers stages nobody asked to have returned — that is what lets a reader decide
        // whether stage 1 earned its place in the pipe.
        let v = plan(
            vec![
                act_node("hits", ActName::FindExact, None),
                act_node(
                    "narrowed",
                    ActName::FindExact,
                    Some(StageInput::Upstream {
                        relation: StageRelation::Bound,
                        stage: name("hits"),
                    }),
                ),
            ],
            vec!["narrowed"],
        );
        let rows = QueryRows {
            populations: vec![],
            hits: vec![],
            tallies: vec![tally("hits", 3, 0), tally("narrowed", 0, 0)],
            refusals: vec![],
        };

        let r = assemble(&v, &rows, &Hydrated::default())
            .expect("every stage in the plan has a tally row");

        assert_eq!(r.returned.len(), 1, "exactly what `returns` asked for");
        assert!(r.returned.contains_key(&name("narrowed")));
        assert_eq!(r.trace.stages.len(), 2, "every stage, returned or not");
    }

    #[test]
    fn a_refused_stage_is_refused_and_never_reported_as_an_honest_empty() {
        // **The collapse this whole path is built to prevent.** A refused stage's CTE is
        // `WHERE false`, so its tally is `produced = 0` — identical to a stage that asked and found
        // nothing. Only the refusal distinguishes them, and rendering `refused` as `empty` tells a
        // caller to rephrase a question that was never asked.
        let v = plan(
            vec![act_node("wide", ActName::FindAboutAnywhere, None)],
            vec!["wide"],
        );
        let rows = QueryRows {
            populations: vec![],
            hits: vec![],
            tallies: vec![tally("wide", 0, 0)],
            refusals: vec![PlanRefusal {
                stage: Some(name("wide")),
                reason: RefusalReason::EmbeddingUnavailable,
                detail: "the server could not compute one".to_string(),
                teaches: None,
            }],
        };

        let r = assemble(&v, &rows, &Hydrated::default())
            .expect("every stage in the plan has a tally row");

        assert_eq!(
            r.returned[&name("wide")].disposition,
            StageDisposition::Refused
        );
        assert_eq!(r.trace.stages[0].disposition, StageDisposition::Refused);

        // The pair rule (ADJ-3): the reason reaches the reader on BOTH carriers, identically —
        // the trace is the only refusal record for an intermediate stage, and the result must not
        // say less than the trace for a returned one.
        let result_refusal = r.returned[&name("wide")]
            .refusal
            .as_ref()
            .expect("a refused result carries its reason");
        let trace_refusal = r.trace.stages[0]
            .refusal
            .as_ref()
            .expect("a refused trace entry carries its reason");
        assert_eq!(result_refusal.reason, RefusalReason::EmbeddingUnavailable);
        assert_eq!(
            result_refusal, trace_refusal,
            "one construction, two carriers"
        );
    }

    /// **A refusal is PER STAGE**, and one composition holding both is the only fixture that can
    /// say so.
    ///
    /// Every refusal test above is single-stage, where "this stage refused" and "the composition
    /// refused" are indistinguishable — so `refusal()` ignoring the stage name it was handed
    /// survived, and one stage's `embedding_unavailable` marking EVERY stage refused was
    /// unwitnessed at the layer that RENDERS it. The compiler asserts the same property on the
    /// emitted text; nothing asserted it on the response.
    ///
    /// The healthy stage is what makes the test bite: without it there is no arm whose disposition
    /// a leaking refusal could wrongly change.
    #[test]
    fn a_stage_refusing_does_not_refuse_the_healthy_stage_beside_it() {
        let v = plan(
            vec![
                act_node("wide", ActName::FindAboutAnywhere, None),
                act_node("exact", ActName::FindExact, None),
            ],
            vec!["wide", "exact"],
        );
        let id = Uuid::from_u128(1);
        let rows = QueryRows {
            populations: vec![],
            hits: vec![hit("exact", id, 0.7)],
            tallies: vec![tally("wide", 0, 0), tally("exact", 1, 0)],
            refusals: vec![PlanRefusal {
                stage: Some(name("wide")),
                reason: RefusalReason::EmbeddingUnavailable,
                detail: "the server could not compute one".to_string(),
                teaches: None,
            }],
        };

        let r = assemble(&v, &rows, &Hydrated::default())
            .expect("every stage in the plan has a tally row");

        assert_eq!(
            r.returned[&name("wide")].disposition,
            StageDisposition::Refused,
            "the stage that could not be served"
        );
        assert_eq!(
            r.returned[&name("exact")].disposition,
            StageDisposition::Answered,
            "a refusal must not travel to a stage that ran — the composition did not refuse, one \
             stage did"
        );
        // And the reason does not travel either: the answered stage's `refusal` is absent on both
        // carriers, so `Some` here would be one stage wearing its neighbour's refusal.
        assert!(r.returned[&name("exact")].refusal.is_none());
        assert!(r
            .trace
            .stages
            .iter()
            .find(|s| s.stage == name("exact"))
            .expect("the exact stage is traced")
            .refusal
            .is_none());
        // And the same distinction in the trace, which is where a reader looks for it.
        let refused: Vec<&StageDisposition> = r
            .trace
            .stages
            .iter()
            .filter(|s| s.disposition == StageDisposition::Refused)
            .map(|s| &s.disposition)
            .collect();
        assert_eq!(refused.len(), 1, "exactly one stage refused: {:?}", r.trace);
    }

    /// **`Extent::Partial` — produced by no test until now**, though `extent` is how a caller decides
    /// whether to page at all.
    ///
    /// `Partial` iff a limit was applied and the stage produced exactly that many. It over-reports
    /// at the boundary and never under-reports, which is the direction that matters: claiming
    /// `complete` over a truncated set would be a false claim about the corpus.
    #[test]
    fn a_stage_that_filled_its_page_reports_partial_rather_than_claiming_completeness() {
        let mut node = act_node("hits", ActName::FindExact, None);
        if let StageNode::Act(a) = &mut node {
            a.terms = std::collections::BTreeMap::from([(BoundTerm::Limit, 2)]);
        }
        let v = plan(vec![node], vec!["hits"]);

        let full = QueryRows {
            populations: vec![],
            hits: vec![],
            tallies: vec![tally("hits", 2, 0)],
            refusals: vec![],
        };
        assert_eq!(
            assemble(&v, &full, &Hydrated::default())
                .expect("every stage in the plan has a tally row")
                .returned[&name("hits")]
                .extent,
            Extent::Partial,
            "a page filled to its limit may have more behind it"
        );

        // The other side of the same boundary, so the test measures the RULE and not a constant.
        let short = QueryRows {
            populations: vec![],
            hits: vec![],
            tallies: vec![tally("hits", 1, 0)],
            refusals: vec![],
        };
        assert_eq!(
            assemble(&v, &short, &Hydrated::default())
                .expect("every stage in the plan has a tally row")
                .returned[&name("hits")]
                .extent,
            Extent::Complete,
            "a page the limit did not fill has nothing behind it"
        );
    }

    #[test]
    fn a_stage_that_asked_and_matched_nothing_is_empty_rather_than_refused() {
        // The other half of the pair. Same zero rows, no refusal — `empty` means "asked, no match",
        // and rephrasing helps this one.
        let v = plan(
            vec![act_node("hits", ActName::FindExact, None)],
            vec!["hits"],
        );
        let rows = QueryRows {
            populations: vec![],
            hits: vec![],
            tallies: vec![tally("hits", 0, 0)],
            refusals: vec![],
        };
        let r = assemble(&v, &rows, &Hydrated::default())
            .expect("every stage in the plan has a tally row");
        assert_eq!(
            r.returned[&name("hits")].disposition,
            StageDisposition::Empty
        );
    }

    #[test]
    fn the_ids_a_stage_was_handed_are_the_upstream_stages_own_tally() {
        // Derived, not measured — and exact. The count of what the upstream produced IS the count of
        // what this stage was handed; asking the database again would ask one statement the same
        // question twice.
        let v = plan(
            vec![
                act_node("hits", ActName::FindExact, None),
                act_node(
                    "narrowed",
                    ActName::FindExact,
                    Some(StageInput::Upstream {
                        relation: StageRelation::Bound,
                        stage: name("hits"),
                    }),
                ),
            ],
            vec!["narrowed"],
        );
        let rows = QueryRows {
            populations: vec![],
            hits: vec![],
            tallies: vec![tally("hits", 12, 0), tally("narrowed", 4, 0)],
            refusals: vec![],
        };

        let r = assemble(&v, &rows, &Hydrated::default())
            .expect("every stage in the plan has a tally row");
        assert_eq!(r.returned[&name("narrowed")].input_ids, 12);
        let traced = r
            .trace
            .stages
            .iter()
            .find(|s| s.stage == name("narrowed"))
            .unwrap();
        assert_eq!(
            traced.input_ids, 12,
            "the trace and the result must not disagree about one number"
        );
    }

    #[test]
    fn a_difference_discloses_which_stage_it_subtracted_and_how_many_it_removed() {
        // **`composition-is-legible` asks per stage "what narrowed what", and for every other
        // combinator the tallies already answer it.** A union or an intersect is symmetric: the
        // reader knows the arms, the arms' sizes are tallied, and the order carries no meaning.
        //
        // A difference is the one combinator where the arms are NOT interchangeable, and where the
        // trace as it stood said nothing about which was which — a combinator contributes no
        // per-input entries, only a summed `input_ids`. So `tasks − declared` and
        // `declared − tasks` were the same trace, and the removal count was left to a reader
        // willing to subtract two stages' tallies and to know which one was the minuend.
        //
        // Carried in `narrowed_by`, which is the existing carrier for exactly this, and with the
        // counts filled — the first narrowing in the contract that can fill them, because both
        // numbers are already in hand. `NarrowedBy`'s own rule is that counts ride "ONLY where the
        // act computes them for free", and here the two tallies ARE the computation.
        let v = plan(
            vec![
                act_node("tasks", ActName::FindExact, None),
                act_node("declared", ActName::FindExact, None),
                StageNode::Combine(CombineNode {
                    name: name("gap"),
                    op: CombineOp::Difference,
                    inputs: vec![name("tasks"), name("declared")],
                }),
            ],
            vec!["tasks"],
        );
        let rows = QueryRows {
            populations: vec![],
            hits: vec![],
            tallies: vec![
                tally("tasks", 31, 0),
                tally("declared", 6, 0),
                tally("gap", 25, 0),
            ],
            refusals: vec![],
        };

        let r = assemble(&v, &rows, &Hydrated::default())
            .expect("every stage in the plan has a tally row");
        let traced = r
            .trace
            .stages
            .iter()
            .find(|s| s.stage == name("gap"))
            .unwrap();
        let [entry] = traced.narrowed_by.as_slice() else {
            panic!("exactly one narrowing; got {:?}", traced.narrowed_by)
        };
        assert_eq!(entry.key, "subtracted");
        assert_eq!(
            entry.value, "declared",
            "the disclosure names the SUBTRAHEND — the arm a reader cannot recover from a \
             symmetric trace"
        );
        assert_eq!(entry.admitted, Some(25), "what survived the subtraction");
        assert_eq!(
            entry.excluded,
            Some(6),
            "|tasks| - |gap|, which is exactly how many the subtraction removed — NOT |declared|, \
             which counts rows that were never in the minuend to begin with"
        );
    }

    /// **The count exists at every layer except the one the reader sees** — and the two ways a
    /// reader was told to recover it both fail on the shape this test builds.
    ///
    /// `final_select` emits a `produced` tally arm for EVERY stage, returned or not, and its own
    /// doc says why they ride in the same statement: *"that is what lets a reader decide whether
    /// stage 2 earned its place"*. [`stage_numbers`] read it, spent it on one boolean
    /// (`answered` vs `empty`) and dropped it. So a reader learned **whether** a stage produced
    /// anything and never **how much**.
    ///
    /// The standing workaround is that a downstream stage's `input_ids` recovers it. It does not,
    /// in two ways that compound, and this is the register-coverage plan measured on prod
    /// `[2026-08-15]` — where **not one of seven stages' counts was knowable** except the single
    /// returned one:
    ///
    ///   * **A combinator contributes no per-input entries**, only a SUM (the `StageNode::Combine`
    ///     arm of [`stage_numbers`]). So `witnessing` and `enabling` — *how many resources declare
    ///     each key*, the question's actual subject — collapse into one number, `47`, and neither
    ///     is recoverable from it.
    ///   * **A terminal combinator has no downstream at all.** `declared` is consumed by nothing
    ///     here, so there is no `input_ids` anywhere carrying its size.
    ///
    /// The asymmetric arm counts are what make this bite: with `20` and `27` the sum identifies
    /// neither, where two equal arms would let a reader halve it and be right by accident.
    #[test]
    fn every_stage_discloses_how_many_it_produced_including_the_ones_no_downstream_can_recover() {
        let v = plan(
            vec![
                // The returned stage is a ranking act, because a selection orders nothing and
                // `StageNotReturnable` refuses it — the same constraint that forces the real
                // composition to return its walk and read the answer's size off the trace.
                act_node("tasks", ActName::FindExact, None),
                act_node("witnessing", ActName::FindResourcesWith, None),
                act_node("enabling", ActName::FindResourcesWith, None),
                StageNode::Combine(CombineNode {
                    name: name("declared"),
                    op: CombineOp::Union,
                    inputs: vec![name("witnessing"), name("enabling")],
                }),
            ],
            // Neither the arms nor the combinator is returned, so every count this test asserts
            // is knowable from the trace or not at all.
            vec!["tasks"],
        );
        let rows = QueryRows {
            populations: vec![],
            hits: vec![],
            tallies: vec![
                tally("tasks", 33, 0),
                tally("witnessing", 20, 0),
                tally("enabling", 27, 0),
                tally("declared", 47, 0),
            ],
            refusals: vec![],
        };

        let r = assemble(&v, &rows, &Hydrated::default())
            .expect("every stage in the plan has a tally row");
        let produced = |stage: &str| {
            r.trace
                .stages
                .iter()
                .find(|s| s.stage == name(stage))
                .unwrap_or_else(|| panic!("every stage is traced; {stage} was not"))
                .produced_ids
        };

        assert_eq!(
            produced("witnessing"),
            20,
            "a non-returned act stage's own row count"
        );
        assert_eq!(
            produced("enabling"),
            27,
            "the sibling arm's, which the sum it is folded into cannot identify"
        );
        assert_eq!(
            produced("declared"),
            47,
            "a terminal combinator's, which no downstream `input_ids` exists to carry"
        );

        let combinator = r
            .trace
            .stages
            .iter()
            .find(|s| s.stage == name("declared"))
            .unwrap();
        assert_eq!(
            combinator.input_ids, 47,
            "the incumbent field is the SUM of the arms — the very conflation `produced_ids` on \
             each arm is what resolves, so a reader can now see 20 and 27 beside it rather than \
             only their total"
        );
    }

    #[test]
    fn a_union_discloses_no_narrowing_because_it_narrows_nothing() {
        // The boundary. A union ADDS, so a `narrowed_by` entry on it would be a disclosure that
        // says the opposite of what happened — and the incumbent behaviour for both symmetric
        // combinators is an empty list, which is correct and stays.
        let v = plan(
            vec![
                act_node("a", ActName::FindExact, None),
                act_node("b", ActName::FindExact, None),
                StageNode::Combine(CombineNode {
                    name: name("merged"),
                    op: CombineOp::Union,
                    inputs: vec![name("a"), name("b")],
                }),
            ],
            vec!["a"],
        );
        let rows = QueryRows {
            populations: vec![],
            hits: vec![],
            tallies: vec![tally("a", 3, 0), tally("b", 4, 0), tally("merged", 6, 0)],
            refusals: vec![],
        };
        let r = assemble(&v, &rows, &Hydrated::default())
            .expect("every stage in the plan has a tally row");
        let traced = r
            .trace
            .stages
            .iter()
            .find(|s| s.stage == name("merged"))
            .unwrap();
        assert!(
            traced.narrowed_by.is_empty(),
            "got: {:?}",
            traced.narrowed_by
        );
    }

    // Five tests about `input_contributed` stood here — the bound-equals-produced derivation, the
    // cannot-report null, the declaration gate, the anchor-input null, and its resource-bound
    // contrast. Deleted with the field (ratification ⟨6⟩/9d, 2026-08-09); the refusal-pair
    // assertions above are the field's replacement disclosure, and the derivation returns with the
    // field when a walk carries its origin.

    /// A minimal hydrated view for a given id. Only `id` is load-bearing below — the assembler
    /// keys on it and copies the rest through.
    fn view(id: Uuid) -> ResourceView {
        ResourceView {
            body_token: None,
            id: ResourceId::from(id),
            r#ref: String::new(),
            title: "A Node".to_string(),
            origin_uri: String::new(),
            kb_context_id: None,
            context_name: None,
            context_slug: None,
            context_owner_ref: None,
            context_ref: None,
            cogmap_id: None,
            cogmap_name: None,
            doc_type_name: "concept".to_string(),
            owner_handle: "someone".to_string(),
            owner_profile_id: ProfileId::from(Uuid::nil()),
            originator_profile_id: ProfileId::from(Uuid::nil()),
            is_active: true,
            created: chrono::DateTime::<chrono::Utc>::from_timestamp(0, 0).expect("epoch"),
            updated: chrono::DateTime::<chrono::Utc>::from_timestamp(0, 0).expect("epoch"),
            changed_by_me_at: None,
            body_hash: None,
            ingest_state: None,
            ingest_ended: None,
            body_storage: None,
            bytes_merkle: None,
            byte_blocks: None,
            managed_meta: Default::default(),
            open_meta: None,
            content: None,
            embedding_status: None,
            reach: None,
        }
    }

    #[test]
    fn a_hit_whose_row_vanished_between_the_two_statements_is_dropped_never_substituted() {
        // `hit_identities` is a second statement; a resource can stop being visible between them.
        // The convention every set read in this crate follows is that the row is simply absent.
        //
        // **Two hits, one hydrated**, because the single-hit version of this test was passing
        // vacuously: with an empty hydration map there is nothing to substitute, so "dropped" and
        // "handed the wrong view" are indistinguishable. Found by probing — the substitution probe
        // did not fail it. The row that survives must be the one that was actually hydrated.
        let present = Uuid::now_v7();
        let vanished = Uuid::now_v7();
        let v = plan(
            vec![act_node("hits", ActName::FindExact, None)],
            vec!["hits"],
        );
        let rows = QueryRows {
            populations: vec![],
            hits: vec![hit("hits", vanished, 0.9), hit("hits", present, 0.5)],
            tallies: vec![tally("hits", 2, 0)],
            refusals: vec![],
        };
        let hydrated = Hydrated {
            views: HashMap::from([(present, view(present))]),
            open_meta: HashMap::new(),
        };

        let r = assemble(&v, &rows, &hydrated).expect("every stage in the plan has a tally row");
        match &r.returned[&name("hits")].produced {
            StageOutput::Resources { hits } => {
                assert_eq!(hits.len(), 1, "the vanished row is dropped");
                assert_eq!(
                    hits[0].resource.id.uuid(),
                    present,
                    "and the surviving hit carries ITS OWN view, never a neighbour's"
                );
                assert_eq!(
                    hits[0].scoring.score,
                    Some(0.5),
                    "with its own score — pairing a view with another row's quantity would be \
                     a confidently wrong answer"
                );
                assert_eq!(
                    hits[0].scoring.score_present,
                    Some(true),
                    "a row that carried its quantity says so"
                );
            }
            other => panic!("expected resources, got {other:?}"),
        }
    }

    /// **A hit whose row carried no quantity signals absence beside the deprecated zero
    /// rendering.**
    ///
    /// The row's quantity column is typed `Option` end to end, and a hit can reach the response
    /// without one while still carrying its membership and its [`ScoreKind`]. The wire keeps the
    /// legacy rendering — `score: 0.0`, always present, so every deployed client keeps parsing —
    /// with `score_present: false` stating which zeros are measurements and which are absence;
    /// internally the absence stays absence. Asserted on the SERIALIZED hit, because the wire is
    /// where the rendering and its signal must agree.
    #[test]
    fn a_hit_whose_row_carried_no_quantity_signals_absence_beside_the_deprecated_zero() {
        let id = Uuid::now_v7();
        let v = plan(
            vec![act_node("hits", ActName::FindExact, None)],
            vec!["hits"],
        );
        let rows = QueryRows {
            populations: vec![],
            hits: vec![HitRow {
                quantity: None,
                ..hit("hits", id, 0.0)
            }],
            tallies: vec![tally("hits", 1, 0)],
            refusals: vec![],
        };
        let hydrated = Hydrated {
            views: HashMap::from([(id, view(id))]),
            open_meta: HashMap::new(),
        };

        let r = assemble(&v, &rows, &hydrated).expect("every stage in the plan has a tally row");
        match &r.returned[&name("hits")].produced {
            StageOutput::Resources { hits } => {
                assert_eq!(
                    hits.len(),
                    1,
                    "the hit survives; only its quantity is absent"
                );
                assert_eq!(
                    hits[0].scoring.score, None,
                    "absence propagates as absence internally, never as a number"
                );
                let json = serde_json::to_value(&hits[0]).expect("the hit serializes");
                assert!(
                    json["scoring"].get("score").is_some(),
                    "the legacy rendering stays on the wire — score is never omitted: {json}"
                );
                assert_eq!(
                    json["scoring"]["score"],
                    serde_json::json!(0.0),
                    "the documented 0.0 rendering of absence"
                );
                assert_eq!(
                    json["scoring"]["score_present"],
                    serde_json::json!(false),
                    "the absence signal names the zero for what it is: {json}"
                );
                assert_eq!(
                    hits[0].scoring.score_kind.as_str(),
                    "fts_norm",
                    "the kind still names what a quantity would be"
                );
            }
            other => panic!("expected resources, got {other:?}"),
        }
    }

    /// **A refused stage cannot claim `complete`.** It never consulted the corpus, so it has nothing
    /// to be complete about — the same false claim as `complete` over a truncated set.
    #[test]
    fn a_refused_stage_reports_an_indeterminate_extent_rather_than_complete() {
        let v = plan(
            vec![act_node("wide", ActName::FindAboutAnywhere, None)],
            vec!["wide"],
        );
        let rows = QueryRows {
            populations: vec![],
            hits: vec![],
            tallies: vec![tally("wide", 0, 0)],
            refusals: vec![PlanRefusal {
                stage: Some(name("wide")),
                reason: RefusalReason::EmbeddingUnavailable,
                detail: "no vector".to_string(),
                teaches: None,
            }],
        };
        let r = assemble(&v, &rows, &Hydrated::default())
            .expect("every stage in the plan has a tally row");
        assert!(
            matches!(
                r.returned[&name("wide")].extent,
                temper_core::types::query::Extent::Indeterminate { .. }
            ),
            "got: {:?}",
            r.returned[&name("wide")].extent
        );
    }

    /// **A `survey` stage reports `Indeterminate`, and the reason names the funnel.** A region
    /// funnel PRODUCES its candidate set rather than selecting from one, so there is no remainder
    /// to report — the same `Indeterminate` the refusal arm returns, reached for a different
    /// reason and through a different arm of `extent_of`.
    ///
    /// `[added — 2026-08-18]` The `survey` arm of `extent_of` was live and untested. Its doc block
    /// claimed for months that `survey` had left `CALLABLE_FRAGMENTS` and no
    /// `ValidatedComposition` could carry a `survey` stage to the function — a stale
    /// unreachability claim that justified the arm having no test. That stopped being true on
    /// 2026-08-16, and PR #708 corrected the claim and widened `extent_of` to run for every
    /// stage, which enlarged the set of compositions reaching this arm. This test fails if the
    /// `survey` arm is removed: without it, a `survey` stage with no refusal and no limit falls
    /// through to `Complete`, which is a false claim over a corpus the survey never counted.
    #[test]
    fn a_survey_stage_reports_an_indeterminate_extent_because_a_funnel_produces_its_set() {
        let v = plan(
            vec![act_node("shape", ActName::Survey, None)],
            vec!["shape"],
        );
        let rows = QueryRows {
            populations: vec![],
            hits: vec![],
            tallies: vec![tally("shape", 0, 0)],
            refusals: vec![],
        };
        let r = assemble(&v, &rows, &Hydrated::default())
            .expect("every stage in the plan has a tally row");
        match &r.returned[&name("shape")].extent {
            temper_core::types::query::Extent::Indeterminate { reason } => {
                assert!(
                    reason.contains("funnel"),
                    "the reason must name the funnel — a funnel produces its candidate set rather \
                     than selecting from one, so there is no remainder to report; got: {reason:?}"
                );
            }
            other => panic!(
                "expected Indeterminate for a survey stage; got {other:?}. Removing the `survey` \
                 arm of `extent_of` makes this fall through to `Complete`, which is a false claim \
                 over a corpus a survey never counted."
            ),
        }
    }

    /// A stage that ran and matched nothing IS complete — an honest zero is a complete answer.
    #[test]
    fn a_stage_that_ran_and_matched_nothing_is_complete_because_it_did_consult_the_corpus() {
        let v = plan(
            vec![act_node("hits", ActName::FindExact, None)],
            vec!["hits"],
        );
        let rows = QueryRows {
            populations: vec![],
            hits: vec![],
            tallies: vec![tally("hits", 0, 0)],
            refusals: vec![],
        };
        let r = assemble(&v, &rows, &Hydrated::default())
            .expect("every stage in the plan has a tally row");
        assert!(matches!(
            r.returned[&name("hits")].extent,
            temper_core::types::query::Extent::Complete
        ));
    }

    /// **A stage with no tally row is a compile/execute contradiction, and the response fails
    /// rather than rendering numbers for it.**
    ///
    /// `compile` emits one tally arm per stage in the plan and each arm yields exactly one row, so
    /// through `run_composition` this state is unreachable — reaching it means the compiler and the
    /// executor disagreed about the plan. The honest failure is the one this file already uses for
    /// contradictions: an opaque 500, detail in the logs. What it replaces rendered
    /// `produced_ids: 0`, `input_unusable: 0` and `extent: complete` for a stage that never ran —
    /// and because `0` is a REAL tally value (refused stages; asked-and-matched-nothing), a
    /// fabricated zero is indistinguishable on the wire from a measured one. There is no serialized
    /// boundary to assert here, and that is the point: the honest shape never produces one.
    #[test]
    fn a_stage_with_no_tally_row_fails_the_response_rather_than_rendering_zeros() {
        let v = plan(
            vec![act_node("hits", ActName::FindExact, None)],
            vec!["hits"],
        );
        let rows = QueryRows {
            populations: vec![],
            hits: vec![],
            tallies: vec![],
            refusals: vec![],
        };

        let r = assemble(&v, &rows, &Hydrated::default());
        assert!(
            matches!(r, Err(ApiError::Internal(_))),
            "a missing tally is a contradiction rendered as a 500, not a stage of zeros: {r:?}"
        );
    }

    /// **An upstream hand-off with no upstream tally fails rather than counting zero ids.**
    ///
    /// `input_ids` for an upstream-fed stage is the upstream stage's own produced tally — derived,
    /// not measured twice. Defaulting an absent tally to `0` would answer *"this stage was handed
    /// nothing"*: a confident, wrong account of the pipe, where the truth is that the number does
    /// not exist.
    #[test]
    fn an_upstream_hand_off_with_no_upstream_tally_fails_rather_than_counting_zero_ids() {
        let v = plan(
            vec![
                act_node("hits", ActName::FindExact, None),
                act_node(
                    "narrowed",
                    ActName::FindExact,
                    Some(StageInput::Upstream {
                        relation: StageRelation::Bound,
                        stage: name("hits"),
                    }),
                ),
            ],
            vec!["narrowed"],
        );
        let rows = QueryRows {
            populations: vec![],
            hits: vec![],
            tallies: vec![tally("narrowed", 4, 0)],
            refusals: vec![],
        };

        let r = assemble(&v, &rows, &Hydrated::default());
        assert!(
            matches!(r, Err(ApiError::Internal(_))),
            "the missing upstream tally is a contradiction, not an empty hand-off: {r:?}"
        );
    }

    /// **A combinator input with no tally row fails the numbers rather than under-counting the total.**
    ///
    /// A combinator's `input_ids` is the sum of its inputs' produced tallies. An input whose tally
    /// row is absent is the same compile/execute contradiction [`required_tally`] names for every
    /// other number on this path; dropping the row from the sum would report a total that never
    /// counts what the combinator was handed. Asserted directly on [`stage_numbers`], because
    /// through `assemble` a plan's every stage is traced — the contradiction surfaces at whichever
    /// site reaches the missing row first, and the sum's own silence must not be one of them.
    #[test]
    fn a_combine_input_with_no_tally_row_fails_rather_than_under_counting_the_total() {
        let node = StageNode::Combine(CombineNode {
            name: name("merged"),
            op: CombineOp::Union,
            inputs: vec![name("tasks"), name("declared")],
        });
        let rows = QueryRows {
            populations: vec![],
            hits: vec![],
            tallies: vec![tally("tasks", 4, 0), tally("merged", 4, 0)],
            refusals: vec![],
        };

        let r = stage_numbers(&node, &rows.index());
        assert!(
            matches!(&r, Err(ApiError::Internal(_))),
            "the missing input tally is a contradiction, not an input the total absorbs: got {:?}",
            r.map(|n| n.input_ids)
        );
    }

    /// **A difference whose minuend has no tally fails rather than fabricating a removal count.**
    ///
    /// `excluded` is `|minuend| − |survived|`. Defaulting the minuend's absent tally to `0` makes
    /// this fixture compute `0 − 25 = −25`: a subtraction that removed NEGATIVE resources, in the
    /// disclosure `narrowed_by` exists to keep honest.
    #[test]
    fn a_difference_with_a_missing_minuend_tally_fails_rather_than_fabricating_a_removal_count() {
        let v = plan(
            vec![
                act_node("tasks", ActName::FindExact, None),
                act_node("declared", ActName::FindExact, None),
                StageNode::Combine(CombineNode {
                    name: name("gap"),
                    op: CombineOp::Difference,
                    inputs: vec![name("tasks"), name("declared")],
                }),
            ],
            vec!["tasks"],
        );
        let rows = QueryRows {
            populations: vec![],
            hits: vec![],
            tallies: vec![tally("declared", 6, 0), tally("gap", 25, 0)],
            refusals: vec![],
        };

        let r = assemble(&v, &rows, &Hydrated::default());
        assert!(
            matches!(r, Err(ApiError::Internal(_))),
            "the missing minuend tally is a contradiction, not a zero to subtract from: {r:?}"
        );
    }

    /// **A tally row that really carries zeros still renders them as zeros.**
    ///
    /// The other half of the rule: failing loudly on an ABSENT tally must not make a PRESENT zero
    /// disappear. A stage that ran and matched nothing — and a refused stage, whose `WHERE false`
    /// CTE tallies the same — carries an honest `produced = 0`, and the wire must keep saying 0
    /// rather than omitting the number. Asserted on the SERIALIZED trace, because the wire is where
    /// a dropped zero and a real zero would come apart.
    #[test]
    fn a_stage_whose_tally_really_is_zero_still_renders_zeros_on_the_wire() {
        let v = plan(
            vec![act_node("hits", ActName::FindExact, None)],
            vec!["hits"],
        );
        let rows = QueryRows {
            populations: vec![],
            hits: vec![],
            tallies: vec![tally("hits", 0, 0)],
            refusals: vec![],
        };

        let r = assemble(&v, &rows, &Hydrated::default())
            .expect("a present tally renders, whatever it counts");
        let traced = r
            .trace
            .stages
            .iter()
            .find(|s| s.stage == name("hits"))
            .expect("every stage is traced");
        let json = serde_json::to_value(traced).expect("the trace serializes");
        assert_eq!(
            json["produced_ids"],
            serde_json::json!(0),
            "a measured zero is a number, not an absence: {json}"
        );
        assert_eq!(
            json["input_unusable"],
            serde_json::json!(0),
            "so is an unusable count of zero: {json}"
        );
    }

    /// `[moved to the selection act — 2026-08-14]` This built the filter on a `find-exact` stage,
    /// which no longer validates: a resource filter on any act but `find-resources-with` is refused
    /// rather than applied. The property is unchanged and so is the assertion — an echoed narrowing
    /// carries no count, because no fragment computes what it dropped and a zero would be a number
    /// nobody measured.
    ///
    /// It also now covers the WHOLE filter rather than `doc_type` alone, which is the half that was
    /// untestable before: with six of the seven fields refused, a `narrowed_by` that reported only
    /// `doc_type` was indistinguishable from one that reported everything it was given.
    ///
    /// `[2026-08-15]` The filter is EIGHT fields now, and the eighth is carried here for the reason
    /// this test exists: a field applied by the fragment and absent from the echo passes every
    /// refusal test, because the answer is correct and only the disclosure is missing.
    #[test]
    fn a_filter_is_echoed_back_without_counts_it_never_measured() {
        let mut node = act_node("sel", ActName::FindResourcesWith, None);
        if let StageNode::Act(a) = &mut node {
            a.resource_filter = Some(ResourceFilter {
                doc_type: vec!["session".to_string(), "task".to_string()],
                tags: vec!["ci".to_string()],
                stage: Some("in-progress".to_string()),
                // The open-key slot `[2026-08-15]`. It is the field most exposed to the
                // applied-but-not-echoed defect, because its key is one the CALLER invents: a
                // reader who cannot find `derived_from` in the trace cannot tell a predicate that
                // ran from one that was dropped.
                properties: vec![temper_core::types::query::PropertyPredicate {
                    key: "derived_from".to_string(),
                    op: temper_core::types::query::PropertyOp::HasKey,
                }],
                ..Default::default()
            });
        }
        // **The selection is not RETURNED, and cannot be** — it orders nothing, so its rows have no
        // quantity to score them and `returns` refuses it as `stage_not_returnable`. Its echo lives
        // in the TRACE, which carries every stage regardless. That is not a workaround for this
        // test; it is the whole reason `narrowed_by` had to keep working for non-returned stages,
        // since the one act whose entire output is a narrowing is the one act whose narrowing would
        // otherwise be undescribable.
        let sink = act_node(
            "hits",
            ActName::FindExact,
            Some(StageInput::Upstream {
                relation: StageRelation::Bound,
                stage: name("sel"),
            }),
        );
        let v = plan(vec![node, sink], vec!["hits"]);
        let rows = QueryRows {
            populations: vec![],
            hits: vec![],
            tallies: vec![tally("sel", 0, 0), tally("hits", 0, 0)],
            refusals: vec![],
        };
        let r = assemble(&v, &rows, &Hydrated::default())
            .expect("every stage in the plan has a tally row");
        let n = &r
            .trace
            .stages
            .iter()
            .find(|t| t.stage == name("sel"))
            .expect("the selection appears in the trace though it returns nothing")
            .narrowed_by;
        // One entry PER VALUE: two doc types, one tag, one stage, one open-key predicate.
        assert_eq!(n.len(), 5, "got: {n:?}");
        assert_eq!(
            n.iter().filter(|e| e.key == "doc_type").count(),
            2,
            "a multi-value field echoes once per value, so `a,b` cannot be read as one value \
             containing a comma"
        );
        assert!(n.iter().any(|e| e.key == "tags" && e.value == "ci"));
        assert!(n
            .iter()
            .any(|e| e.key == "stage" && e.value == "in-progress"));
        // The KEY is the value, matching the edge sibling: the operator is in the request the
        // caller still holds, and echoing `values` would put caller-supplied JSON of arbitrary
        // size into every response's disclosure.
        assert!(n
            .iter()
            .any(|e| e.key == "property" && e.value == "derived_from"));
        assert!(
            n.iter()
                .all(|e| e.admitted.is_none() && e.excluded.is_none()),
            "absent, never a zero it did not measure"
        );
    }

    /// **The acts the compiler emits the wide core for must want a vector — and when they stop, the
    /// symptom is a plausible refusal rather than an error.**
    ///
    /// `wants_a_vector` is what decides whether the server embeds on the caller's behalf. Answer
    /// `false` for a find-about stage and nothing fails loudly: [`text_to_embed`] finds nothing to
    /// embed, `compile` takes its no-embedding arm, and the stage refuses `EmbeddingUnavailable` —
    /// which is indistinguishable from outside from a genuine ONNX failure. That is how a hardcoded
    /// `"search_wide"` here survived the `served_by` repoint of 2026-08-12 with no test going red:
    /// there was no find-about case in `query_run_composition_test.rs`, and `/api/query` had no
    /// route, so the door would have opened already broken.
    ///
    /// `[closed — 2026-08-13]` `query_run_composition_test.rs::server_side_embedding` now drives a
    /// find-about stage through `prepare → compile → execute` against a real corpus, so the same
    /// drift reddens an integration test as well as this family assertion. **That does not retire
    /// this one**: the integration test covers the two acts that exist, and this covers whichever
    /// acts the family declares, which is the half that a NEW act added later falls into.
    ///
    /// **Derived from the family, not written as an act list**, so an act added later that the
    /// compiler emits the wide core for is covered with no edit here — and so the count assertion,
    /// not a per-act one, is what catches the drift. An EMPTY derivation is the exact defect: it
    /// means `served_by` no longer maps through `CALLABLE_FRAGMENTS`.
    #[test]
    fn every_act_the_compiler_emits_the_wide_core_for_wants_a_vector() {
        use temper_core::types::query::search_family;

        let wide: Vec<ActName> = search_family()
            .into_iter()
            .filter(|d| {
                d.served_by
                    .as_deref()
                    .and_then(emitted_fragment_for)
                    .is_some_and(|f| f == EMIT_FIND_WIDE)
            })
            .map(|d| d.name)
            .collect();

        assert_eq!(
            wide.len(),
            2,
            "`find-about-anywhere` and `find-about-within` are both served by the wide core; the \
             derivation found {wide:?}. Zero means `served_by` and `CALLABLE_FRAGMENTS` have drifted \
             apart and every find-about stage is about to refuse EmbeddingUnavailable"
        );

        for act in wide {
            assert!(
                wants_a_vector(&act_node("s", act.clone(), None)),
                "{act:?} is served by the wide core and must want a vector"
            );
        }

        assert!(
            !wants_a_vector(&act_node("s", ActName::FindExact, None)),
            "the exact arm binds no vector — embedding for it pays ONNX inference to produce a \
             value nothing binds, and a failure would then refuse a stage that never needed one"
        );

        // `[added — 2026-08-16]` Survey also wants a vector — its within-region ranking is by
        // `query_cos` (the resource's embedding similarity to the query). Without server-side
        // embedding, survey would refuse `EmbeddingUnavailable` for every API/MCP caller that
        // cannot embed client-side, which is exactly the gap `wants_a_vector` exists to close.
        assert!(
            wants_a_vector(&act_node("s", ActName::Survey, None)),
            "survey is served by the survey core and must want a vector — its within-region rank \
             is by query_cos, which needs the query embedded"
        );
    }
    /// **The disclosure `survey` declares, aggregated from the rows that carry it.**
    ///
    /// One entry per REGION, not per resource: a survey row projects `region_score AS quantity`, so
    /// every resource in one region carries that region's score, and distinct `(region, quantity)`
    /// pairs are the matched set exactly rather than approximately.
    #[test]
    fn a_survey_stage_discloses_each_matched_region_once_ordered_by_score() {
        // **The best-scoring region deliberately has the HIGHEST id.** The dedup runs through a
        // `BTreeMap` keyed on region id, so a fixture whose id order already agrees with its score
        // order witnesses nothing about the sort — bite-probed: the first version of this test
        // passed with `sort_by` deleted. Here the two orders disagree, so the sort is load-bearing.
        let (best, worst) = (Uuid::from_u128(9), Uuid::from_u128(2));
        let rows = QueryRows {
            populations: vec![],
            hits: vec![
                hit_in_region("s1", Uuid::from_u128(11), worst, 0.44),
                hit_in_region("s1", Uuid::from_u128(12), best, 0.91),
                hit_in_region("s1", Uuid::from_u128(13), best, 0.91),
            ],
            tallies: vec![tally("s1", 3, 0)],
            refusals: vec![],
        };
        let d = disclosed_regions_for("s1", &rows.index());
        assert_eq!(d.len(), 2, "one entry per region, not per resource");
        assert_eq!(d[0].region_id, best, "ordered by score, best first");
        assert_eq!(d[0].region_score, 0.91);
        assert_eq!(d[1].region_id, worst);
    }

    /// Ties break on id so two identical runs cannot disagree about order — a trace that reorders
    /// between runs is not something a reader can diff.
    ///
    /// **What this does and does not witness, stated so it is not over-read.** It passes with
    /// `sort_by` deleted, because the dedup's `BTreeMap` already yields ids in order and the sort's
    /// `then_with` is therefore redundant for the tie case. What it guards is the PROPERTY, not
    /// that one mechanism: swap the `BTreeMap` for a `HashMap` and this is the test that fails.
    #[test]
    fn regions_tied_on_score_are_ordered_by_id_so_the_trace_is_stable() {
        let (lo, hi) = (Uuid::from_u128(3), Uuid::from_u128(7));
        let rows = QueryRows {
            populations: vec![],
            hits: vec![
                hit_in_region("s1", Uuid::from_u128(11), hi, 0.5),
                hit_in_region("s1", Uuid::from_u128(12), lo, 0.5),
            ],
            tallies: vec![tally("s1", 2, 0)],
            refusals: vec![],
        };
        let d = disclosed_regions_for("s1", &rows.index());
        assert_eq!(
            d.iter().map(|r| r.region_id).collect::<Vec<_>>(),
            vec![lo, hi]
        );
    }

    /// Empty for every act that is not a survey — the column is `NULL` in their arms.
    #[test]
    fn a_walk_stage_discloses_no_regions() {
        let rows = QueryRows {
            populations: vec![],
            hits: vec![hit("w", Uuid::from_u128(10), 0.7)],
            tallies: vec![tally("w", 1, 0)],
            refusals: vec![],
        };
        assert!(disclosed_regions_for("w", &rows.index()).is_empty());
    }

    /// **A negative score must survive the carrier.**
    ///
    /// `region_score` spans `[-0.57, 1.05]`. Clamping into `[0,1]` would silently settle the OPEN
    /// blend ruling `[2026-08-14]` — invisibly, because a clamped number looks exactly like a
    /// well-behaved score.
    #[test]
    fn a_negative_region_score_survives_the_aggregation() {
        let rows = QueryRows {
            populations: vec![],
            hits: vec![hit_in_region(
                "s1",
                Uuid::from_u128(10),
                Uuid::from_u128(1),
                -0.57,
            )],
            tallies: vec![tally("s1", 1, 0)],
            refusals: vec![],
        };
        assert_eq!(
            disclosed_regions_for("s1", &rows.index())[0].region_score,
            -0.57
        );
    }

    /// **The pair rule, asserted rather than assumed.**
    ///
    /// The trace covers every stage and the results only the returned ones, so two copies of one
    /// fact are free to drift. They cannot here because both read one `disclosed_regions_for`
    /// definition — and this test is what keeps that true when someone edits one call site.
    #[test]
    fn the_trace_and_the_result_carry_the_same_disclosed_regions() {
        let v = plan(vec![act_node("s1", ActName::Survey, None)], vec!["s1"]);
        let id = Uuid::from_u128(10);
        let rows = QueryRows {
            populations: vec![],
            hits: vec![hit_in_region("s1", id, Uuid::from_u128(1), 0.9)],
            tallies: vec![tally("s1", 1, 0)],
            refusals: vec![],
        };
        let hydrated = Hydrated {
            views: HashMap::from([(id, view(id))]),
            open_meta: HashMap::new(),
        };
        let r = assemble(&v, &rows, &hydrated).expect("every stage in the plan has a tally row");
        let trace = r
            .trace
            .stages
            .iter()
            .find(|s| s.stage == name("s1"))
            .expect("every stage has a trace entry");
        let result = &r.returned[&name("s1")];
        assert_eq!(result.disclosed_regions, trace.disclosed_regions);
        assert_eq!(result.disclosed_regions.len(), 1);
    }

    /// **The embed phase spends ONE budget window, whatever the plan asks.**
    ///
    /// This is the bound, stated in the only observable it has. *"Bounded once"* means the phase
    /// costs one `query_embed_budget()` for a plan with sixty-four distinct questions exactly as it
    /// does for one — and a plan that embeds within its budget answers identically either way, so
    /// there is nothing in a response to assert on. The alternatives witness the wrong thing:
    /// timing witnesses speed, and `ceil(N/32)` ORT runs witnesses throughput.
    ///
    /// **What it bites** `[probed — 2026-08-28]`: against the loop this replaced — one
    /// `embed_query_text` per distinct question, each under its own budget — `budget_windows`
    /// reports `MANY_QUESTIONS`, because that loop's bound grew with the plan and a bound that
    /// grows with the request is not a bound on the request.
    ///
    /// **It asserts nothing about whether the embed SUCCEEDED**, and must not: the attempt needs
    /// ONNX at runtime, which only the embed-gated CI job has. `budget_windows` is the count of
    /// attempts, which is the same number whether the model loads or not — and that independence is
    /// what lets the bound be witnessed on every machine rather than in one job.
    #[tokio::test]
    async fn the_embed_phase_costs_one_budget_window_whatever_the_plan_asks() {
        // No env is set here, and that is deliberate `[2026-08-28, found in review]`. An earlier
        // version squeezed `TEMPER_QUERY_EMBED_BUDGET_MS` to 1 ms to keep the test quick — which is
        // process-global, never restored, read by sibling tests running on other threads in this
        // same binary, and unsound besides (`set_var` is `unsafe` from edition 2024). Its own
        // comment admitted the value had no bearing on the assertion, which is the tell that it
        // should not have been there: this counts budget WINDOWS, and that number is the same
        // whether the embed succeeds, fails, or times out.
        const MANY_QUESTIONS: usize = 64;
        let stages: Vec<StageNode> = (0..MANY_QUESTIONS)
            .map(|i| {
                StageNode::Act(ActInvocation {
                    order: None,
                    name: name(&format!("s{i}")),
                    act: ActName::FindAboutAnywhere,
                    // DISTINCT text per stage — the point of the count. Identical questions
                    // deduplicate through `texts_to_embed`'s `BTreeSet`, which would make this
                    // pass for the wrong reason.
                    intention: Some(Intention {
                        query: format!("question {i}"),
                        embedding: None,
                    }),
                    inputs: vec![],
                    terms: Default::default(),
                    resource_filter: None,
                    edge_filter: None,
                    properties: vec![],
                    artifact_filter: vec![],
                })
            })
            .collect();
        let mut c = Composition {
            outcome: OutcomeDeclaration { returns: vec![] },
            stages,
        };

        let phase = embed_missing_intentions(&mut c).await;
        assert_eq!(
            phase.asked, MANY_QUESTIONS,
            "the fixture must actually ask that many distinct questions, or the count below is \
             bounded by something other than the phase"
        );
        assert_eq!(
            phase.budget_windows, 1,
            "the embed phase must spend one budget window for the whole composition; \
             {} questions cost {}",
            phase.asked, phase.budget_windows
        );
    }

    /// **An over-budget composition is refused by the GATE, so it pays no ONNX at all.**
    ///
    /// `[added — 2026-08-28]` This is what moving the gate from the shape half to the full pass
    /// bought. `IntentionBudgetExceeded` is a capability refusal — what this deployment can embed
    /// is a fact about the machine — so a gate that saw only shape would have embedded the plan
    /// first and refused it afterwards, spending the exact budget the refusal exists to protect.
    ///
    /// Asserted through [`prepare`] rather than through `validate`, because `validate` would answer
    /// the same either way; it is the ORDER that this change moved, and `prepare` is where the
    /// order lives.
    #[tokio::test]
    async fn an_over_budget_composition_is_refused_before_the_embed() {
        let per_stage = temper_core::types::query::composition::MAX_INTENTION_QUERY_BYTES;
        let over =
            temper_core::types::query::composition::MAX_COMPOSITION_INTENTION_BYTES / per_stage + 1;
        let stages: Vec<StageNode> = (0..over)
            .map(|i| {
                StageNode::Act(ActInvocation {
                    order: None,
                    name: name(&format!("s{i}")),
                    act: ActName::FindAboutAnywhere,
                    intention: Some(Intention {
                        // Distinct per stage so nothing dedups the cost away, and at the per-stage
                        // ceiling so every stage is individually legal.
                        query: format!("{i:04}{}", "x".repeat(per_stage - 4)),
                        embedding: None,
                    }),
                    inputs: vec![],
                    terms: Default::default(),
                    resource_filter: None,
                    edge_filter: None,
                    properties: vec![],
                    artifact_filter: vec![],
                })
            })
            .collect();
        let c = Composition {
            outcome: OutcomeDeclaration {
                returns: vec![ReturnSpec {
                    stage: name("s0"),
                    with: vec![],
                }],
            },
            stages,
        };

        let refusals = prepare(c, &ShapeContext::empty())
            .await
            .expect_err("over budget must not be prepared");
        assert!(
            refusals
                .iter()
                .any(|r| r.reason == RefusalReason::IntentionBudgetExceeded),
            "got: {refusals:?}"
        );
    }

    /// **The contract's declared vector dimension and the model's are one number.**
    ///
    /// `[added — 2026-08-28]` `MAX_EMBEDDING_DIM` is published on `Intention::embedding` so a
    /// wrong-shaped vector is a typed refusal instead of pgvector's complaint redacted to a 500.
    /// It is a repeated literal, because temper-core cannot depend on temper-ingest — and a
    /// repeated literal with no test is how the contract comes to describe a model nobody runs.
    /// This crate links both, so this is where the two can be compared at all.
    #[test]
    fn the_published_vector_dimension_is_the_model_that_produces_it() {
        assert_eq!(
            temper_core::types::query::composition::MAX_EMBEDDING_DIM,
            temper_ingest::embed::EMBEDDING_DIM,
            "the dimension `/api/query` publishes and the one the embedder emits have diverged; a \
             caller obeying the contract would now be refused by the database"
        );
    }

    /// A composition with nothing to embed makes no attempt at all — zero windows, not one.
    ///
    /// The counterpart the count above cannot make on its own: a `budget_windows` hard-coded to 1
    /// would satisfy that assertion and be wrong here, and "the server tried and failed" is a
    /// different thing to report than "there was nothing to try".
    #[tokio::test]
    async fn a_composition_with_no_questions_makes_no_embed_attempt() {
        let mut c = Composition {
            outcome: OutcomeDeclaration { returns: vec![] },
            // `follow-from` walks edges rather than searching by vector, so its intention — which
            // `act_node` supplies — is never a text this phase embeds.
            stages: vec![act_node("s1", ActName::FollowFrom, None)],
        };
        let phase = embed_missing_intentions(&mut c).await;
        assert_eq!(phase.asked, 0);
        assert_eq!(
            phase.budget_windows, 0,
            "nothing to embed is not an attempt"
        );
    }

    // ── Artifact asks through the gate, the embed and the seal ──────────────────────────────────

    use std::cell::Cell;
    use temper_core::types::artifact_ask::{
        ArtifactAsk, ArtifactPredicate, LoadedShape, ShapeLoad,
    };
    use temper_core::types::ids::ShapeId;
    use temper_core::types::query::PropertyOp;

    fn shape_id(n: u128) -> ShapeId {
        ShapeId::from(Uuid::from_u128(n))
    }

    /// Shape `n`, loaded, in one context home and one family, declaring `schema`.
    fn loaded_shape(n: u128, schema: serde_json::Value) -> LoadedShape {
        LoadedShape {
            shape_id: shape_id(n),
            shape_version: 1,
            home_anchor_table: "kb_contexts".to_string(),
            home_anchor_id: Uuid::from_u128(0xc0),
            kind_owner_table: "kb_profiles".to_string(),
            kind_owner_id: Uuid::from_u128(0xd0),
            artifact_kind: "measurement".to_string(),
            schema,
        }
    }

    /// An ask of shape `n` that each of `paths` is present.
    fn has_keys(n: u128, paths: &[&str]) -> ArtifactAsk {
        ArtifactAsk {
            shape: shape_id(n),
            predicates: paths
                .iter()
                .map(|p| ArtifactPredicate {
                    path: vec![p.to_string()],
                    op: PropertyOp::HasKey,
                })
                .collect(),
            intent: vec![],
            include_folded: false,
            shape_states: vec![],
        }
    }

    /// A `find-resources-with` stage carrying `asks` and no question — the act asks the corpus
    /// nothing.
    fn selecting(n: &str, asks: Vec<ArtifactAsk>) -> StageNode {
        let mut node = act_node(n, ActName::FindResourcesWith, None);
        if let StageNode::Act(a) = &mut node {
            a.intention = None;
            a.artifact_filter = asks;
        }
        node
    }

    fn bounded_by(stage: &str) -> Option<StageInput> {
        Some(StageInput::Upstream {
            relation: StageRelation::Bound,
            stage: name(stage),
        })
    }

    fn embed_phases_entered() -> usize {
        EMBED_PHASES_ENTERED.with(Cell::get)
    }

    /// **A composition whose one fault is an unaskable shape is refused at the gate, and the embed
    /// is never entered.** The plan pipes a selection asking shape 1 into a `find-about-within`
    /// whose question the server would embed. Against a context where shape 1 is `NotAskable`, the
    /// refusal is that arm's own, at the selection's stage, and the only one — and the embed phase
    /// was not entered, so no ONNX was paid for a plan that cannot run. The same plan against a
    /// context where shape 1 loaded is prepared, and enters the embed once: the control that shows
    /// the counter sees the phase at all.
    ///
    /// Bites the gate removed from `gate_embed_seal` (embedding unconditionally): the refused plan
    /// enters the embed phase once.
    #[tokio::test]
    async fn an_unaskable_shape_is_refused_at_the_gate_and_no_embed_is_paid() {
        let plan = |asks: Vec<ArtifactAsk>| {
            let mut about = act_node("about", ActName::FindAboutWithin, bounded_by("sel"));
            if let StageNode::Act(a) = &mut about {
                a.intention = Some(Intention {
                    query: "kestrel migration routes".to_string(),
                    embedding: None,
                });
            }
            Composition {
                outcome: OutcomeDeclaration {
                    returns: vec![ReturnSpec {
                        stage: name("about"),
                        with: vec![],
                    }],
                },
                stages: vec![selecting("sel", asks), about],
            }
        };

        let unaskable: ShapeContext = [(shape_id(1), ShapeLoad::NotAskable)].into_iter().collect();
        let before = embed_phases_entered();
        let refusals = prepare(plan(vec![has_keys(1, &["unit"])]), &unaskable)
            .await
            .expect_err("the shape cannot be asked");
        assert_eq!(
            embed_phases_entered() - before,
            0,
            "a plan the gate refuses pays no embed"
        );
        let mut expected = ShapeLoad::NotAskable
            .loaded()
            .expect_err("NotAskable refuses");
        expected.stage = Some(name("sel"));
        assert_eq!(
            refusals,
            vec![expected],
            "the plan's one fault, and only it"
        );

        let askable: ShapeContext = [(
            shape_id(1),
            ShapeLoad::Loaded(loaded_shape(
                1,
                serde_json::json!({ "properties": { "unit": { "type": "string" } } }),
            )),
        )]
        .into_iter()
        .collect();
        let before = embed_phases_entered();
        prepare(plan(vec![has_keys(1, &["unit"])]), &askable)
            .await
            .expect("the same plan, its shape loaded, is prepared");
        assert_eq!(
            embed_phases_entered() - before,
            1,
            "the control: an admitted plan enters the embed phase once"
        );
    }

    /// **An applied artifact filter is echoed in the narrowing disclosure, read from the seal**: one
    /// entry per sealed ask, keyed `artifact_shape` and naming the shape it was validated against —
    /// and nothing of the predicates. The same sealed asks beside a node whose own filter was
    /// cleared still echo, so the echo's source is the seal and never the caller's filter.
    ///
    /// Bites the echo removed (no entry), and the echo read from `inv.artifact_filter` (the cleared
    /// node echoes nothing).
    #[test]
    fn an_applied_artifact_filter_is_echoed_from_the_seal() {
        let schema = serde_json::json!({ "properties": { "unit": {}, "count": {} } });
        let shapes: ShapeContext = [1, 2]
            .into_iter()
            .map(|n| {
                (
                    shape_id(n),
                    ShapeLoad::Loaded(loaded_shape(n, schema.clone())),
                )
            })
            .collect();
        let c = Composition {
            outcome: OutcomeDeclaration {
                returns: vec![ReturnSpec {
                    stage: name("hits"),
                    with: vec![],
                }],
            },
            stages: vec![
                selecting("sel", vec![has_keys(1, &["unit"]), has_keys(2, &["count"])]),
                act_node("hits", ActName::FindExact, bounded_by("sel")),
            ],
        };
        let v = validate(&c, &mut shapes.session()).expect("both asks lie inside their shapes");
        let sealed = v.asks(&name("sel"));
        let expected = vec![
            ("artifact_shape".to_string(), shape_id(1).to_string()),
            ("artifact_shape".to_string(), shape_id(2).to_string()),
        ];
        let pairs = |node: &StageNode| -> Vec<(String, String)> {
            narrowed_by(node, sealed, &no_rows().index())
                .expect("an act stage's narrowing reads no tallies")
                .iter()
                .map(|n| (n.key.clone(), n.value.clone()))
                .collect()
        };
        let node = &c.stages[0];
        assert_eq!(pairs(node), expected);

        let mut cleared = node.clone();
        if let StageNode::Act(a) = &mut cleared {
            a.artifact_filter.clear();
        }
        assert_eq!(pairs(&cleared), expected, "the echo reads the seal");
    }

    /// The `n`th (`1 <= n < 64`) of a run of asks naming both of the shape's paths, each with its
    /// own subset of the intents and the shape states: different asks, walking the same paths.
    fn two_path_ask(n: usize) -> ArtifactAsk {
        use temper_core::types::artifact_ask::{ARTIFACT_INTENTS, ASKABLE_SHAPE_STATES};
        let pick = |terms: &[&str], bits: usize| -> Vec<String> {
            terms
                .iter()
                .enumerate()
                .filter(|(i, _)| ((bits >> i) & 1) == 1)
                .map(|(_, t)| t.to_string())
                .collect()
        };
        ArtifactAsk {
            intent: pick(&ARTIFACT_INTENTS, n & 7),
            shape_states: pick(&ASKABLE_SHAPE_STATES, (n >> 3) & 7),
            ..has_keys(1, &["p0", "p1"])
        }
    }

    /// **Through `gate_embed_seal`, the gate and the seal share one ask session**, and a
    /// many-stage composition over one shape costs one walk: sixteen selections, each asking a
    /// different ask of a shape with two paths. After the gate, the embed and the seal, the session
    /// has walked the shape once, and answered every one of the sixteen asks a second time from
    /// what the gate validated — which is the seal re-validating them, walking nothing. That each
    /// path is reached once is pinned in temper-core
    /// (`a_many_stage_composition_over_one_shape_costs_one_walk_across_gate_and_seal`).
    ///
    /// That `prepare` hands both passes one session is structural rather than witnessed here:
    /// `prepare` begins exactly one session and calls this function, which holds no
    /// [`ShapeContext`] and so cannot begin another.
    ///
    /// Bites `gate_embed_seal` sealing through a session other than the one it is handed (given the
    /// context and sealing through `shapes.session()`): the handed session then answers nothing
    /// again, and `answered_again` reads 0.
    #[tokio::test]
    async fn the_gate_and_the_seal_share_one_ask_session_through_gate_embed_seal() {
        const STAGES: usize = 16;
        let shape = loaded_shape(
            1,
            serde_json::json!({
                "properties": {
                    "p0": { "type": "string" },
                    "p1": { "type": "string" }
                }
            }),
        );
        let shapes: ShapeContext = [(shape_id(1), ShapeLoad::Loaded(shape))]
            .into_iter()
            .collect();
        let mut stages: Vec<StageNode> = (0..STAGES)
            .map(|i| selecting(&format!("sel{i}"), vec![two_path_ask(i + 1)]))
            .collect();
        stages.push(act_node("hits", ActName::FindExact, bounded_by("sel0")));
        let c = Composition {
            outcome: OutcomeDeclaration {
                returns: vec![ReturnSpec {
                    stage: name("hits"),
                    with: vec![],
                }],
            },
            stages,
        };

        let mut session = shapes.session();
        let v = gate_embed_seal(c, &mut session)
            .await
            .expect("every stage's ask lies inside its shape");
        assert_eq!(session.shapes_walked(), 1, "one walk for sixteen stages");
        assert_eq!(
            session.answered_again(),
            STAGES,
            "the seal answered every ask from the gate's session"
        );
        for i in 0..STAGES {
            assert_eq!(
                v.asks(&name(&format!("sel{i}"))).len(),
                1,
                "sealed at sel{i}"
            );
        }
    }

    // ── What each artifact ask counted, on the trace ────────────────────────────────────────────

    /// Shape `n` as [`loaded_shape`] builds it, in the same home but its own family
    /// (`artifact_kind` `kind`), so two shapes can share one stage (`check_scope` admits asks of
    /// two families in one home).
    fn shape_of_family(n: u128, kind: &str, schema: serde_json::Value) -> LoadedShape {
        LoadedShape {
            artifact_kind: kind.to_string(),
            ..loaded_shape(n, schema)
        }
    }

    /// Shapes 1 (`measurement`) and 2 (`run`), in one home, each declaring `unit` and `count`.
    fn two_family_shapes() -> ShapeContext {
        let schema = serde_json::json!({ "properties": { "unit": {}, "count": {} } });
        [
            shape_of_family(1, "measurement", schema.clone()),
            shape_of_family(2, "run", schema),
        ]
        .into_iter()
        .map(|s| (s.shape_id, ShapeLoad::Loaded(s)))
        .collect()
    }

    fn returning_hits(stages: Vec<StageNode>) -> ValidatedComposition {
        let c = Composition {
            outcome: OutcomeDeclaration {
                returns: vec![ReturnSpec {
                    stage: name("hits"),
                    with: vec![],
                }],
            },
            stages,
        };
        validate(&c, &mut two_family_shapes().session()).expect("every ask lies inside its shape")
    }

    /// `sel` asks shape 1 for `unit`, then shape 2 for `count`, and feeds a returned `hits`. Two
    /// asks of two shapes, so a position and a shape are each a fact about the filter.
    fn two_asks_plan() -> ValidatedComposition {
        returning_hits(vec![
            selecting("sel", vec![has_keys(1, &["unit"]), has_keys(2, &["count"])]),
            act_node("hits", ActName::FindExact, bounded_by("sel")),
        ])
    }

    /// One population row for ask `position` of `stage`, shape `shape` in force, with four counts
    /// distinct from each other and derived from `matched`, so a column read for another shows.
    fn population(stage: &str, position: i64, shape: u128, matched: i64) -> PopulationRow {
        PopulationRow {
            stage: stage.to_string(),
            position,
            in_force_shape_id: Some(shape_id(shape).uuid()),
            in_force_shape_version: Some(1),
            declared_satisfied: 10 * matched,
            declared_not_satisfied: 20 * matched,
            declared_not_yet_checked: 30 * matched,
            matched,
        }
    }

    fn rows_with(stages: &[&str], populations: Vec<PopulationRow>) -> QueryRows {
        QueryRows {
            hits: vec![],
            tallies: stages.iter().map(|s| tally(s, 0, 0)).collect(),
            populations,
            refusals: vec![],
        }
    }

    fn rows_for_two_asks(populations: Vec<PopulationRow>) -> QueryRows {
        rows_with(&["sel", "hits"], populations)
    }

    fn trace_of<'r>(r: &'r QueryResponse, stage: &str) -> &'r StageTrace {
        r.trace
            .stages
            .iter()
            .find(|s| s.stage == name(stage))
            .expect("the stage is traced")
    }

    fn sel_trace(r: &QueryResponse) -> &StageTrace {
        trace_of(r, "sel")
    }

    fn refused(stage: &str) -> PlanRefusal {
        PlanRefusal {
            stage: Some(name(stage)),
            reason: RefusalReason::EmbeddingUnavailable,
            detail: "a refusal recorded by hand".to_string(),
            teaches: None,
        }
    }

    /// **One entry per sealed ask, in filter order, each naming its own shape and reading its own
    /// row.** The asks are of two shapes, so the seal's `(shape_id, shape_version)` tells the
    /// entries apart; the rows carry different counts and in-force shapes, so an entry reading the
    /// other ask's row is visible too. Every count is copied from its own column. A stage that asks
    /// nothing (`hits`) carries no entries.
    ///
    /// Bites reading the asks in another order (`asks.iter().rev().enumerate()` in
    /// `artifact_ask_traces`): entry 0 then names shape 2. And bites a column copied from its
    /// neighbour (`declared_not_satisfied: row.declared_satisfied`).
    #[test]
    fn each_sealed_ask_is_traced_in_filter_order_from_its_own_population_row() {
        let v = two_asks_plan();
        let rows = rows_for_two_asks(vec![population("sel", 1, 2, 5), population("sel", 0, 1, 3)]);

        let r = assemble(&v, &rows, &Hydrated::default()).expect("every ask has its row");
        let entries = &sel_trace(&r).artifact_asks;
        let got: Vec<(usize, ShapeId, i32, Option<ShapeId>)> = entries
            .iter()
            .map(|e| {
                (
                    e.position,
                    e.shape_id,
                    e.shape_version,
                    e.in_force.map(|f| f.shape_id),
                )
            })
            .collect();
        assert_eq!(
            got,
            vec![
                (0, shape_id(1), 1, Some(shape_id(1))),
                (1, shape_id(2), 1, Some(shape_id(2))),
            ]
        );
        let counts: Vec<ArtifactAskPopulation> = entries.iter().map(|e| e.population).collect();
        assert_eq!(
            counts,
            vec![
                ArtifactAskPopulation {
                    declared_satisfied: 30,
                    declared_not_satisfied: 60,
                    declared_not_yet_checked: 90,
                    matched: 3,
                },
                ArtifactAskPopulation {
                    declared_satisfied: 50,
                    declared_not_satisfied: 100,
                    declared_not_yet_checked: 150,
                    matched: 5,
                },
            ]
        );
        assert_eq!(
            entries[0].in_force,
            Some(ShapeSuccessor {
                shape_id: shape_id(1),
                shape_version: 1,
            })
        );
        assert!(
            trace_of(&r, "hits").artifact_asks.is_empty(),
            "a stage that asks nothing"
        );
    }

    /// **Two asking stages, each reading its own rows.** `sel_a` and `sel_b` each ask at position
    /// 0 and carry different counts there; their `union` feeds the returned `hits`. Each stage's
    /// entry carries its own count.
    ///
    /// Bites the index keyed by position alone (in `QueryRows::index`, `(p.stage.as_str(),
    /// p.position)` → `("", p.position)`, with `population` looking up `("", position)`): both
    /// entries read whichever row came first.
    #[test]
    fn two_asking_stages_each_read_their_own_population_rows() {
        let v = returning_hits(vec![
            selecting("sel_a", vec![has_keys(1, &["unit"])]),
            selecting("sel_b", vec![has_keys(2, &["unit"])]),
            StageNode::Combine(CombineNode {
                name: name("both"),
                op: CombineOp::Union,
                inputs: vec![name("sel_a"), name("sel_b")],
            }),
            act_node("hits", ActName::FindExact, bounded_by("both")),
        ]);
        let rows = rows_with(
            &["sel_a", "sel_b", "both", "hits"],
            vec![population("sel_a", 0, 1, 3), population("sel_b", 0, 2, 7)],
        );

        let r = assemble(&v, &rows, &Hydrated::default()).expect("each ask has its row");
        let of = |stage: &str| -> Vec<(ShapeId, i64)> {
            trace_of(&r, stage)
                .artifact_asks
                .iter()
                .map(|e| (e.shape_id, e.population.matched))
                .collect()
        };
        assert_eq!(of("sel_a"), vec![(shape_id(1), 3)]);
        assert_eq!(of("sel_b"), vec![(shape_id(2), 7)]);
    }

    /// **A stage whose asks ran, missing a population row, fails the response** — as a stage missing
    /// its tally does, and for the same reason: a row of zeros is a real answer ("nothing governed
    /// here"), so absence substituted by zeros would be that answer, invented.
    ///
    /// Bites `required_population` defaulting to a row of zeros: the response assembles, with ask
    /// 1 reporting a population nobody counted.
    #[test]
    fn a_stage_whose_asks_ran_without_a_population_row_fails_the_response() {
        let v = two_asks_plan();
        let rows = rows_for_two_asks(vec![population("sel", 0, 1, 3)]);
        assert!(
            assemble(&v, &rows, &Hydrated::default()).is_err(),
            "ask 1 ran and has no row"
        );
    }

    /// **A population row no sealed ask accounts for fails the response too**: a position past the
    /// seal's asks, a stage that asks nothing, a refused stage (its asks did not run), and a second
    /// row for one ask are each the compiler and the executor disagreeing about the plan.
    ///
    /// Bites removing `every_population_was_asked_for` from `assemble`: each response assembles,
    /// with the stray row silently dropped. The refused case alone bites dropping
    /// `rows.refusal(&p.stage).is_some()` from that function: the refused stage's row is then
    /// accepted and never attached.
    #[test]
    fn a_population_row_no_sealed_ask_accounts_for_fails_the_response() {
        let v = two_asks_plan();
        let both = || vec![population("sel", 0, 1, 3), population("sel", 1, 2, 5)];
        assert!(
            assemble(&v, &rows_for_two_asks(both()), &Hydrated::default()).is_ok(),
            "the control: exactly the rows the seal asks for"
        );
        for stray in [
            population("sel", 2, 1, 1),
            population("hits", 0, 1, 1),
            population("sel", 1, 2, 5),
        ] {
            let mut populations = both();
            populations.push(stray.clone());
            assert!(
                assemble(&v, &rows_for_two_asks(populations), &Hydrated::default()).is_err(),
                "a row for ask {} of `{}` the plan did not ask for, or a second one",
                stray.position,
                stray.stage
            );
        }

        let mut refused_with_a_row = rows_for_two_asks(vec![population("sel", 0, 1, 3)]);
        refused_with_a_row.refusals = vec![refused("sel")];
        assert!(
            assemble(&v, &refused_with_a_row, &Hydrated::default()).is_err(),
            "a refused stage ran no asks, so a population row for it is a contradiction"
        );
    }

    /// **A refused stage carries no entries and needs no rows.** A refused stage's body runs no act,
    /// so `compile` arms it no population, and the assembler exempts exactly the stages a refusal
    /// names: a refusal recorded for `sel` assembles with no population rows and an empty
    /// `artifact_asks`. (A selection has no compile-time refusal, so this is reached only with
    /// hand-built rows.)
    ///
    /// Bites dropping the refusal check from `artifact_ask_traces`: the refused stage then requires
    /// rows it was never given, and the response fails.
    #[test]
    fn a_refused_stage_carries_no_artifact_ask_entries() {
        let v = two_asks_plan();
        let mut rows = rows_for_two_asks(vec![]);
        rows.refusals = vec![refused("sel")];
        let r = assemble(&v, &rows, &Hydrated::default())
            .expect("a refused stage owes no population rows");
        assert!(sel_trace(&r).artifact_asks.is_empty());
        assert_eq!(sel_trace(&r).disposition, StageDisposition::Refused);
    }

    /// **A refusal exempts only the stage it names.** With `hits` refused, `sel` — which ran — still
    /// owes its rows and still carries its entries.
    ///
    /// A selection downstream of a refusal (the tainted, unrefused case) is not expressible: a
    /// selection admits no upstream stage (`find-resources-with` takes `Context`/`Cogmap` bounds
    /// only), so no validated plan holds one. The rule it would test — only a refusal exempts —
    /// is this one, from the other side. Bites an exemption wider than the named stage (in
    /// `artifact_ask_traces`, `rows.refusal(stage).is_some()` → any refusal in the response): `sel`
    /// then carries nothing.
    #[test]
    fn a_refusal_exempts_only_the_stage_it_names() {
        let v = two_asks_plan();
        let mut rows =
            rows_for_two_asks(vec![population("sel", 0, 1, 3), population("sel", 1, 2, 5)]);
        rows.refusals = vec![refused("hits")];
        let r = assemble(&v, &rows, &Hydrated::default()).expect("sel's rows are all there");
        assert_eq!(sel_trace(&r).artifact_asks.len(), 2);
        let mut empty = rows_for_two_asks(vec![]);
        empty.refusals = vec![refused("hits")];
        assert!(
            assemble(&v, &empty, &Hydrated::default()).is_err(),
            "and without its rows, sel fails the response although another stage refused"
        );
    }
}
