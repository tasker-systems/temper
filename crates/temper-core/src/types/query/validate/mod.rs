//! The pure static validator.
//!
//! It decides everything a composition can be refused for BEFORE any SQL exists, against
//! `search_family()` and no database: topology (cycles, dangling references, duplicate names,
//! combinator arity, unknown return stages) and declaration conformance (input kinds, bound terms,
//! filters, region provenance, the threaded intention, property predicates, and surface
//! reachability). It extends contract §4.1.1's static-refusal rule from bound terms to the whole
//! plan shape (spec §5).
//!
//! Two properties are the point. `validate` returns **every** refusal, not the first — a caller
//! repairing a plan should see all of it in one round trip. And [`ValidatedComposition`] is
//! parse-don't-validate: its fields are private and this is the only constructor, so the compiler
//! cannot be handed a plan that skipped these checks.
//!
//! **It answers two different questions, and they are two modules.** `shape` asks whether the
//! composition is *expressible* — true of the plan and the published wire contract alone, so it
//! cannot change under a caller's feet. `capability` asks whether THIS server has built the
//! thing, which moves with every beat. [`validate`] is both; [`validate_shape`] is the first
//! alone, which is what a client may run locally against a server whose binary it does not share.

mod asks;
mod capability;
mod shape;

pub use asks::{asked_shape_ids, shapes_to_load, MAX_ASKED_SHAPES, MAX_ASKS_PER_REQUEST};

// The per-candidate caps, for the artifact ask's own caps to mirror (spec
// 2026-10-19-asking-artifacts-by-what-they-are §3.4, *Caps*): one definition of each number.
pub(crate) use capability::{MAX_PER_CANDIDATE_PREDICATES, MAX_PER_CANDIDATE_PROBES};

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

use crate::types::artifact_ask::{AskSession, RefusalTeaching, ValidatedAsk};

use super::act::{ActName, ActQuantity, Disclosure};
use super::composition::{Composition, ReturnSpec, StageNode};
use super::disposition::RefusalReason;
use super::hits::ScoreKind;
use super::registry::declaration;
use super::scalars::BoundTerm;
use super::stage::{ProducedVariant, StageName};

/// Declared mechanic (`served_by`) → the SQL function the compiler actually emits.
///
/// An act whose `served_by` is absent here is declared and built but not reachable from THIS
/// surface — refused as [`RefusalReason::NotSeparablyReachable`], never as `NotImplemented`.
///
/// A MAP rather than a set since beat D, and the key and value still differ for the find acts —
/// but `[corrected — 2026-08-12]` NOT for the reason this comment used to give. It said `served_by`
/// "must keep naming what `/api/search` calls … while `/api/query` emits the fragment that accepts
/// `p_bound_ids uuid[]`", which put the gated twins on one side of the split and the door on the
/// other. That distinction is gone: `/api/search` gained a resource bound, its read path was
/// repointed, and the twin is now exactly what the deployed door calls — so `served_by` names
/// `query_find_exact` and this map is keyed on it.
///
/// **What the split IS, and it is the durable one: GATED entry point → UNGATED core.** The values
/// are the ungated cores (`20260808000030`), never the twins. `/api/query` hoists the visibility
/// relation into ONE CTE and hands it to every stage, which is only possible against a fragment
/// that does not gate internally — a twin per stage would recompute `resources_visible_to` N times,
/// since the planner does not dedupe it across call sites. `/api/search` runs one stage and so
/// enters at the gated twin. Still ONE BODY per arm: `search_exact` → `query_find_exact` →
/// `__temper_ungated_find_exact`, three signatures over one implementation.
/// A caller of this map must therefore already hold an RBAC verdict — in this crate the map only
/// decides reachability, and the sole emitter of these names is
/// `temper_substrate::readback::query_plan::emit_ungated_core_call`, which supplies that verdict
/// itself rather than taking it as an argument.
///
/// Membership is what decides `NotSeparablyReachable`, and it is keyed on served-by names and NEVER
/// on `build_state`. What holds that rule today is `substantiate`: `Served`, with a real mechanic
/// (`resource_standing_shape`), and absent here — so a rule keyed on the discriminant would admit
/// an act this surface cannot emit. **The `Fused` half of that argument no longer has a witness**:
/// `[2026-08-16]` `follow-from` and `survey` both LEFT this map's absent set — `follow-from` on
/// 2026-08-14, `survey` on 2026-08-16 — so the only act absent from it is `substantiate`, which is
/// `Served` and unreachable. The `Fused` discriminant no longer agrees with this map about anything,
/// because nothing absent from this map carries it. One direction, said as one direction.
///
/// `[2026-08-16]` **`survey` JOINED this map.** It was absent through beat C because
/// `wayfind_region_scores` takes a `p_lens` no slot supplies. The `p_lens` blocker was settled:
/// `NULL` is correct, not just a default — the lens is a clustering-time parameter, and `NULL` at
/// query time reads the baked salience (verified from the SQL body and production data). The
/// `query_survey` wrapper (migration 20260816000020) passes `p_lens = NULL` as a constant and
/// joins matched regions to member resources. Survey now produces RESOURCES (the ratified ⟨3⟩
/// redesign), not regions; regions move to `discloses`. See the design spec (01a00c0b-200c).
///
/// `[joined — 2026-08-14]` **`follow-from` left the absent set.** It was absent for the same
/// reason — `search_graph_expand` takes `p_depth`/`p_gamma` no slot supplies — and the answer was
/// not a slot for either. Both are DEFINITIONAL rather than caller inputs (the act fixes depth at 2
/// and gamma at the rate its `orders_by` sentence describes), so `query_follow_from` takes them and
/// the compiler passes constants. What the act needed a slot for was the seed set it already had,
/// and the bound it did not — `20260814000030` plus `inputs: Vec<StageInput>`.
///
/// `[added — 2026-08-14]` `find-resources-with` joins as the third member. It is the first entry
/// whose fragment takes NO intention and returns NO quantity — the map says nothing about either,
/// which is why it needed no widening to admit one.
///
/// `[added — 2026-08-16]` `survey` joins as the fifth member. It is the first entry whose fragment
/// takes BOTH `p_visible_ids` and `p_principal` — the others take only `p_visible_ids` — because
/// `wayfind_region_scores` applies its own region visibility by principal. The `p_principal` is
/// the compiler's `$1`, not a second id set.
///
/// `[changed — 2026-11-07]` `query_follow_from`'s fragment is now `__temper_ungated_follow_from_homed`
/// (`20261119000010`). It also takes the compiler's `$1`, as the anchor reader that decides
/// whether a walked edge's home is readable. The 10-arity name it replaced admits no edge.
///
/// `[added — 2026-11-14]` `list-resources-with` joins as the sixth member. Its fragment calls the
/// selection core unchanged and takes the same two authorization inputs in the same roles, plus a
/// resource bound (`20261128000010`).
const CALLABLE_FRAGMENTS: &[(&str, &str)] = &[
    ("query_find_exact", "__temper_ungated_find_exact"),
    (
        "query_find_resources_with",
        "__temper_ungated_find_resources_with",
    ),
    ("query_find_wide", "__temper_ungated_find_wide"),
    ("query_follow_from", "__temper_ungated_follow_from_homed"),
    (
        "query_list_resources_with",
        "__temper_ungated_list_resources_with",
    ),
    ("query_survey", "__temper_ungated_survey"),
];

/// The fragment the compiler emits for a declared mechanic, or `None` if this surface cannot reach
/// it. The compiler reads this so the reachability rule and the emission cannot disagree — two
/// lists would drift, and the drift would be a stage that validates and then compiles to nothing.
pub fn emitted_fragment_for(served_by: &str) -> Option<&'static str> {
    CALLABLE_FRAGMENTS
        .iter()
        .find(|(mechanic, _)| *mechanic == served_by)
        .map(|(_, fragment)| *fragment)
}

/// One reason a plan is not executable. Static — no database was consulted.
///
/// **On the wire**, in `ErrorBody.error.details.refusals`: a rejected composition answers 400 with
/// ALL of these at once, never just the first, because repairing a plan one refusal per round trip
/// is the experience that design avoids. It carries the generation derives for that reason — it
/// went without them while nothing could return it, and a door is now being built that does.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "web-api", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "typescript", ts(export, export_to = "query.ts"))]
#[cfg_attr(feature = "mcp", derive(schemars::JsonSchema))]
pub struct PlanRefusal {
    /// The stage it attaches to, when it attaches to one.
    ///
    /// `None` for a refusal about the composition as a whole — a cycle, a dangling reference, a
    /// duplicate name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stage: Option<StageName>,
    pub reason: RefusalReason,
    /// Human-readable, at the depth the asker's standing allows.
    pub detail: String,
    /// What the refusal teaches, as data rather than prose — the shape's own vocabulary for an
    /// artifact ask refused against it (spec 2026-10-19-asking-artifacts-by-what-they-are §3.5).
    ///
    /// Additive: absent when a refusal has nothing to teach, so a refusal from an older producer
    /// parses unchanged and an older client skips the field.
    ///
    /// **Boxed** so a refusal stays pointer-small: refusals travel by value through the query
    /// pipeline (`Result<_, PlanRefusal>` in the compiler), and a teaching inline would make every
    /// one of them pay its size. A `Box` serializes as what it holds, so the wire is unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub teaches: Option<Box<RefusalTeaching>>,
}

/// A composition that has passed every static check, in topological order.
///
/// Parse-don't-validate: the fields are private and [`validate`] is the only constructor, so a
/// compiler that accepts this type cannot be handed an unvalidated plan.
///
/// **It seals the asks it admitted** (spec `2026-10-19-asking-artifacts-by-what-they-are` §4.3
/// item 3): each stage's `artifact_filter`, validated — the defaults applied, an array path's
/// values wrapped, and the identity of the shape version each was validated against. What runs is
/// read from here, never from the caller's asks, so the statement and the trace see what the seal
/// checked and nothing else: one source for each fact.
#[derive(Debug, Clone)]
pub struct ValidatedComposition {
    composition: Composition,
    ordered: Vec<StageNode>,
    asks: BTreeMap<StageName, Vec<ValidatedAsk>>,
}

impl ValidatedComposition {
    /// Nodes in dependency order — every node appears after all of its upstreams.
    pub fn ordered(&self) -> &[StageNode] {
        &self.ordered
    }

    pub fn composition(&self) -> &Composition {
        &self.composition
    }

    pub fn returns(&self) -> &[ReturnSpec] {
        &self.composition.outcome.returns
    }

    /// A stage's asks as the seal validated them, in its `artifact_filter`'s order — the `i`th is
    /// the filter's `i`th. Empty for a stage that asks nothing, or for a name no stage carries.
    pub fn asks(&self, stage: &StageName) -> &[ValidatedAsk] {
        self.asks.get(stage).map_or(&[], Vec::as_slice)
    }
}

fn refusal(
    stage: Option<&StageName>,
    reason: RefusalReason,
    detail: impl Into<String>,
) -> PlanRefusal {
    PlanRefusal {
        stage: stage.cloned(),
        reason,
        detail: detail.into(),
        teaches: None,
    }
}

/// An act's name as the caller wrote it, for a refusal to quote back.
///
/// Through serde rather than a second match, so a refusal can never name an act by a spelling the
/// wire does not accept — which would tell a caller to retry something unparseable.
fn act_wire_name(act: &ActName) -> String {
    serde_json::to_string(act)
        .map(|s| s.trim_matches('"').to_string())
        .unwrap_or_else(|_| format!("{act:?}"))
}

/// A bound term as the caller wrote it, for a refusal to quote back.
///
/// Same reason and same mechanism as [`act_wire_name`], and the omission was the same shape: three
/// refusal details rendered `{term:?}`, so a caller who sent `"regions": 200` was told about *the
/// `Regions` bound term*, greps their own request for `Regions`, and finds nothing. `BoundTerm`
/// carries `rename_all = "snake_case"`, so the Debug spelling is never the wire spelling for any
/// member. One naming convention, held by going through serde rather than by remembering.
fn term_wire_name(term: &BoundTerm) -> String {
    serde_json::to_string(term)
        .map(|s| s.trim_matches('"').to_string())
        .unwrap_or_else(|_| format!("{term:?}"))
}

/// The fragments that answer by VECTOR, and therefore the acts whose question the server embeds.
///
/// `[moved here from temper-services — 2026-08-28]` The names are `CALLABLE_FRAGMENTS`' own, which
/// is what makes this reachable from this crate at all; `temper-substrate` carries `EMIT_FIND_WIDE`
/// and `EMIT_SURVEY` as the same two strings for the compiler's use.
const VECTOR_FRAGMENTS: [&str; 2] = ["__temper_ungated_find_wide", "__temper_ungated_survey"];

/// Whether this node's act searches by vector, read off the declared mechanic rather than a
/// hardcoded act list — so an act served by the wide arm is covered without an edit here.
///
/// **Two hops, and the second is why this is not a string comparison against `served_by`.**
/// `served_by` names what the deployed `/api/search` door calls and is ALLOWED to move; it moved to
/// `query_find_wide` once, and the comparison that had been written against the old spelling
/// returned `false` for both wide acts, so every find-about stage refused `EmbeddingUnavailable`
/// for exactly the callers the server embeds on behalf of. Going through [`emitted_fragment_for`]
/// asks the question the answer depends on.
pub fn wants_a_vector(node: &StageNode) -> bool {
    match node {
        StageNode::Act(inv) => declaration(&inv.act)
            .and_then(|d| d.served_by)
            .and_then(|mechanic| emitted_fragment_for(&mechanic))
            .is_some_and(|fragment| VECTOR_FRAGMENTS.contains(&fragment)),
        StageNode::Combine(_) => false,
    }
}

/// The query text this node needs the SERVER to embed, trimmed — or `None`, for four different
/// reasons that must not be collapsed: this act does not search by vector; it carries no question;
/// the caller already sent a vector; or the question is empty.
///
/// **The text is TRIMMED**, matching `substrate_read::embed_query_if_missing`. Two questions
/// differing only in surrounding whitespace are one question.
pub fn text_to_embed(node: &StageNode) -> Option<&str> {
    if !wants_a_vector(node) {
        return None;
    }
    let StageNode::Act(inv) = node else {
        return None;
    };
    let intention = inv.intention.as_ref()?;
    if intention.embedding.is_some() {
        return None;
    }
    let query = intention.query.trim();
    (!query.is_empty()).then_some(query)
}

/// Every DISTINCT question this composition needs embedded, in a stable order.
///
/// **Distinct query TEXT, not per stage** — two properties rather than one. Two stages naming the
/// same string must not pay ONNX twice; and they must not be able to receive two *different*
/// vectors for one question. A `BTreeSet` gives both, and gives a deterministic embed order free.
///
/// `[moved here from temper-services — 2026-08-28, found in review]` It lived beside the embedder,
/// and `capability::validate_intention_budget` — which must bound exactly this set — approximated
/// it instead: it summed every un-embedded intention, counting a question asked by seventeen stages
/// seventeen times and counting `follow-from`'s intention, which is never embedded at all. So the
/// budget refused plans whose real cost was a fraction of the counted one. One definition, two
/// callers, and the bound is now over the same set the embedder builds.
pub fn texts_to_embed(c: &Composition) -> BTreeSet<String> {
    c.stages
        .iter()
        .filter_map(text_to_embed)
        .map(str::to_string)
        .collect()
}

/// The wire spelling of any serializable value a refusal names, for the same reason
/// [`term_wire_name`] exists: a caller greps their own request for the token they sent, and a Rust
/// variant name is not in it. `EdgeKind::LeadsTo` is `leads_to` on the wire, and
/// `ResourceSection::OpenMeta` is `open-meta`.
///
/// `[added — 2026-08-28, found in review]` Two new refusals rendered `{:?}` and named neither.
pub(super) fn wire_name<T: serde::Serialize + std::fmt::Debug>(value: &T) -> String {
    serde_json::to_string(value)
        .map(|s| s.trim_matches('"').to_string())
        .unwrap_or_else(|_| format!("{value:?}"))
}

/// The declared stages indexed by name, **first wins**.
///
/// One definition, called by both passes. A duplicate name is refused by [`shape`], but the two
/// passes still have to agree about which of the two nodes they are talking about while they say
/// so — and two inline builds are two places for that to diverge.
fn index_by_name(c: &Composition) -> BTreeMap<&str, &StageNode> {
    let mut by_name: BTreeMap<&str, &StageNode> = BTreeMap::new();
    for node in &c.stages {
        by_name.entry(node.name().as_str()).or_insert(node);
    }
    by_name
}

/// What a composition WOULD return, derived from the act declarations without running anything.
///
/// This exists because `QueryResponse.returned` is an open map and has to be: its keys are whatever
/// the caller named their stages, and the shape under each depends on which act that stage runs.
/// That is a dependency from the request to the response, and **OpenAPI has no way to express it**.
/// A reader of the schema alone learns only *"some stage names, each holding one of four
/// variants."*
///
/// This closes it for one specific composition. Every fact it needs is already declared — an act's
/// `produces` and `orders_by` give the output variant, and its `discloses` gives which optional
/// fields will be filled — so it COMPUTES rather than guesses, and touches no rows.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "web-api", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "typescript", ts(export, export_to = "query.ts"))]
#[cfg_attr(feature = "mcp", derive(schemars::JsonSchema))]
pub struct ValidationOutcome {
    /// The stages in the order they will run — the topological sort, which is not the order they
    /// were listed in and which a DAG does not otherwise reveal.
    pub order: Vec<StageName>,
    /// Exactly the keys `QueryResponse.returned` will carry, and what will be under each.
    ///
    /// **This is the part the schema cannot say for itself.**
    pub will_return: BTreeMap<StageName, WillReturn>,
}

/// What one returned stage will carry.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "web-api", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "typescript", ts(export, export_to = "query.ts"))]
#[cfg_attr(feature = "mcp", derive(schemars::JsonSchema))]
pub struct WillReturn {
    pub act: ActName,
    /// Which `StageOutput` variant this stage will carry: resources, or regions.
    pub produced: ProducedVariant,
    /// The score kind every row of this stage will carry, typed exactly as the rows carry it.
    ///
    /// The envelope tags currency only, so `produced` alone does not distinguish two acts that
    /// both return resources — this is what completes the answer, and it is the SAME type a hit
    /// holds, so a caller compares it directly rather than across a translation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub score_kind: Option<ScoreKind>,
    /// The quantity its rows will be ordered by, with its range. Absent for an act that orders
    /// nothing — which, since every returnable act orders something, does not happen today.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub orders_by: Option<ActQuantity>,
    /// Which optional fields will be FILLED rather than null, for this act.
    ///
    /// Read it and you know in advance whether asking for `located_at` is worth doing — rather
    /// than discovering a null in a response and having to guess whether it means *cannot* or
    /// *none*.
    pub discloses: Vec<Disclosure>,
}

impl ValidationOutcome {
    /// Compute what this composition would return. No database, no execution.
    ///
    /// Takes a [`ValidatedComposition`] rather than a `Composition` on purpose: parse-don't-validate
    /// means the topological order is already computed and every declaration-driven check has
    /// already passed, so this cannot be asked about a plan that would be refused.
    pub fn of(v: &ValidatedComposition) -> ValidationOutcome {
        let order = v
            .ordered()
            .iter()
            .map(|n| n.name().clone())
            .collect::<Vec<_>>();

        let by_name: BTreeMap<&str, &StageNode> = v
            .composition()
            .stages
            .iter()
            .map(|n| (n.name().as_str(), n))
            .collect();

        let will_return = v
            .returns()
            .iter()
            .filter_map(|ret| {
                // A combinator node names no act, so it has no declared response shape. It cannot
                // be a returned stage today — `emit_combine_body` passes ids through and no act
                // hydrates them — so it is SKIPPED rather than guessed at. The absence is visible:
                // a caller sees a key they asked for missing from `will_return`, which is the
                // honest answer to "what will this give me", not a fabricated one.
                let StageNode::Act(inv) = by_name.get(ret.stage.as_str())? else {
                    return None;
                };
                let decl = declaration(&inv.act)?;
                Some((
                    ret.stage.clone(),
                    WillReturn {
                        act: inv.act.clone(),
                        produced: decl.produced_variant()?,
                        score_kind: decl.score_kind(),
                        orders_by: decl.orders_by.clone(),
                        discloses: decl.discloses.clone(),
                    },
                ))
            })
            .collect();

        ValidationOutcome { order, will_return }
    }
}

/// Validate a composition against `search_family()`, the plan's own topology, and the shapes its
/// artifact asks name. Returns ALL refusals, never just the first.
///
/// **The asks are validated through `session`, the request's one [`AskSession`]**, begun from the
/// shapes the caller loaded before the gate (`ShapeContext::session`). A composition carrying no
/// asks reads nothing from it, so every ask-free caller passes the session of
/// `ShapeContext::empty()` and validates exactly as it would without one; an ask validated against
/// a context that does not hold its shape is refused `shape_not_askable`, never admitted.
///
/// **A gate and a seal pass the same session.** The session keeps each ask's answer, keyed by the
/// ask's JSON text, and the walk of each shape it has read — so the seal, re-validating the asks
/// the gate admitted, is answered from that memo, spends nothing and cannot refuse them for work
/// the gate already paid. Nothing may rewrite an ask between the two: an ask the seal sees
/// differently is an ask it validates afresh. A session begun twice — once per pass — builds every
/// walk twice and halves what one request may spend.
///
/// The request caps on asks and shapes ([`shapes_to_load`]) are decided before any ask is read; a
/// composition over them has no ask validated at all, and neither has one the shape pass refused
/// for its text or value budget.
pub fn validate(
    c: &Composition,
    session: &mut AskSession<'_>,
) -> Result<ValidatedComposition, Vec<PlanRefusal>> {
    let (mut errs, ordered) = shape::validate_shape_indexed(c);
    let over_budget = over_a_composition_budget(&errs);

    // The capability pass has two halves and only its per-stage half is gated on the topology.
    // This one reads no stage graph — it compares each `returns` entry's `with` against a
    // constant — so a cycle takes nothing away from its answer, and gating it would drop a
    // refusal a cyclic plan used to receive. Every refusal, not the first, is this module's rule.
    capability::validate_returns(c, &mut errs);

    // The embed bound, composition-level and ungated on topology for the same reason as the line
    // above: it compares a sum against a constant and reads no stage graph. Capability rather than
    // shape because what a deployment can embed inside one budget is a fact about the machine, not
    // about the wire — see `RefusalReason::IntentionBudgetExceeded`.
    capability::validate_intention_budget(c, &mut errs);

    // The per-stage half runs only when the DAG is acyclic, which is the incumbent behaviour and
    // exactly what the pinned rule is about — `reachable ACTS keep the cycle the sole finding`.
    // Per-stage findings over a graph that is not a graph would be findings about a plan that
    // cannot be read.
    //
    // The asks follow the same rule: their request caps are composition-level and always counted,
    // and the asks themselves are validated only over a graph that sorts, inside the budgets.
    let sealed = asks::validate_asks(c, ordered.is_some() && !over_budget, session, &mut errs);
    if let Some(ordered) = ordered {
        let by_name = index_by_name(c);
        capability::validate_stages(c, &by_name, &mut errs);
        if errs.is_empty() {
            return Ok(ValidatedComposition {
                composition: c.clone(),
                ordered,
                asks: sealed,
            });
        }
    }

    Err(errs)
}

/// Expressibility alone — every refusal that is true of the plan and the published contract
/// without consulting what this server has built. It exists for a local `--check`: a client may
/// run this against a plan it will send to a server whose binary it does not share.
///
/// `[shipped — 2026-08-13]` This said *"No such command ships yet; PR C adds `temper query --check`
/// as its first caller."*
///
/// **It has ONE caller** `[was two — 2026-08-28]`: `temper query --check`.
/// `temper_services::backend::query_read::prepare` ran it as the gate before embedding and now runs
/// the full [`validate`], because the embed budget the gate must see is a CAPABILITY refusal. (Named,
/// not linked — that crate depends on this one, so a link would point up the dependency graph.)
///
/// One function still, so a plan checked locally and a plan checked by the server cannot disagree
/// about what "well-formed" means — but **this is now strictly weaker than the server's first
/// check**, and describing it as the same pass is the drift that sentence was written to forbid.
///
/// **What it still cannot see is capability** — spec §C: *"it reports expressibility and says so —
/// it cannot speak to what the server has implemented and does not try."* That is why `--check`
/// ships a disclosure rather than a verdict: a plan naming an act this deployment has not made
/// reachable is shape-clean here and refused there.
///
/// **Artifact asks are checked for form only** — the request caps, empty and over-long paths, the
/// intent and state vocabularies, the per-ask caps, values no stored content can hold. Whether a
/// path, operator or value lies inside its shape needs the shape, which only the server loads, so
/// a `--check` that passes has not checked any ask against its shape and must say so. Nor does it
/// refuse `include_folded: true`: whether that is served is the server's capability, which a client
/// cannot know, so only [`validate`] declines it. Over a composition-wide budget no ask's form is
/// checked, as the server reads none.
pub fn validate_shape(c: &Composition) -> Vec<PlanRefusal> {
    let (mut errs, ordered) = shape::validate_shape_indexed(c);
    let over_budget = over_a_composition_budget(&errs);
    asks::check_forms(c, ordered.is_some() && !over_budget, &mut errs);
    errs
}

/// The capability pass alone, as THIS build declares it: what this binary's registry has built and
/// admits. It exists for `temper query --check`, which reports these findings as a separate,
/// advisory tier beside [`validate_shape`]'s refusals `[ruled — 2026-11-27, Pete, ruling 33]`.
///
/// **Its findings are only as current as the build that ran it.** A server newer than the client
/// may admit what this refuses (a new act, a new filter field, a wider section list), and an older
/// one may refuse what this admits. So a caller reporting them must never call them refusals: the
/// server that runs the plan decides. That is the shape module's rule for the seam, kept by the
/// caller rather than by moving any check across it.
///
/// **The same halves [`validate`] runs, in the same order, gated the same way**: the `returns`
/// half and the embed budget always, the per-stage half only over a plan whose stages sort. What it
/// leaves out is the asks' shape-dependent checks, which need shapes only the server loads;
/// [`validate_shape`] already checks the asks' form. `validate_shape` plus this is therefore every
/// refusal [`validate`] raises for an ask-free plan, which
/// `the_offline_passes_together_raise_what_the_server_raises` holds.
pub fn validate_capability(c: &Composition) -> Vec<PlanRefusal> {
    let (_, ordered) = shape::validate_shape_indexed(c);
    let mut errs = Vec::new();
    capability::validate_returns(c, &mut errs);
    capability::validate_intention_budget(c, &mut errs);
    if ordered.is_some() {
        let by_name = index_by_name(c);
        capability::validate_stages(c, &by_name, &mut errs);
    }
    errs
}

/// Whether the shape pass refused a composition-wide budget — text or predicate values. Such a
/// composition is refused whatever its asks say, and an ask's refusal is not actionable until the
/// plan is shrunk, so neither [`validate`] nor [`validate_shape`] reads its asks: the server reads
/// none into its session, which keeps what a session holds inside those budgets
/// (`MAX_ASKS_PER_REQUEST` sizes it), and the offline check refuses the same plan with the same
/// ask refusals — the request caps, and nothing per ask.
fn over_a_composition_budget(errs: &[PlanRefusal]) -> bool {
    errs.iter().any(|r| {
        matches!(
            r.reason,
            RefusalReason::TextBudgetExceeded | RefusalReason::PropertyValueBudgetExceeded
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::graph::EdgeKind;
    use crate::types::ids::CogmapId;
    use crate::types::query::composition::{
        intention_budget_bytes, CombineNode, CombineOp, Composition, Intention, OutcomeDeclaration,
        MAX_EMBEDDING_DIM, MAX_INTENTION_QUERY_BYTES, MAX_STAGES,
    };
    use crate::types::query::envelope::ActInvocation;
    use crate::types::query::filter::MAX_FILTER_VALUES;
    use crate::types::query::filter::{
        property_value_bytes, property_value_nodes, EdgeFilter, FacetPredicate, OrdOp, PropertyOp,
        PropertyPredicate, ResourceFilter, TimeRange, MAX_COMPOSITION_PROPERTY_VALUE_BYTES,
        MAX_COMPOSITION_TEXT_BYTES, MAX_FILTER_STRING_BYTES, MAX_PROPERTY_VALUE_BYTES,
        MAX_PROPERTY_VALUE_NODES, MAX_TITLE_CONTAINS_BYTES,
    };
    use crate::types::query::id_set::{IdKind, IdProvenance, IdSet, MAX_ID_SET_IDS};
    use crate::types::query::scalars::BoundTerm;
    use uuid::Uuid;
    // Named here rather than reached through `super::*`: the checks that read them moved into
    // `shape` and `capability`, so this module no longer imports them for its own use.
    use crate::types::query::stage::{StageInput, StageRelation};
    use crate::types::resource_view::ResourceSection;
    use std::collections::BTreeMap;

    use crate::types::artifact_ask::ShapeContext;

    /// [`super::validate`] with no shapes loaded — the context of every composition here that asks
    /// nothing. The one validator, through the same path an ask-free request takes; the tests that
    /// carry asks call [`super::validate`] with a session of their own.
    fn validate(c: &Composition) -> Result<ValidatedComposition, Vec<PlanRefusal>> {
        super::validate(c, &mut ShapeContext::empty().session())
    }

    /// The relation that makes a plan legal for this act: `follow-from` seeds, everything else
    /// bounds. Chosen so the input-kind check reads the right acceptance list — a test about
    /// topology should not fail on a relation mismatch it did not mean to introduce.
    fn natural_relation(a: ActName) -> StageRelation {
        if a == ActName::FollowFrom {
            StageRelation::Seed
        } else {
            StageRelation::Bound
        }
    }

    /// A minimal legal act node.
    ///
    /// The relation is REWRITTEN onto whatever input it is handed, rather than being a parameter
    /// of every call site. Callers build inputs with [`caller_ids`] / [`upstream`] and get the
    /// relation their act needs; a test that wants a DELIBERATELY wrong relation uses
    /// [`act_with_relation`] and says so in its name.
    fn act(name: &str, a: ActName, input: Option<StageInput>) -> StageNode {
        let relation = natural_relation(a.clone());
        act_with_relation(name, a, input, relation)
    }

    /// A stage carrying MORE than one input — the shape `inputs: Vec<StageInput>` exists for.
    fn act_with_inputs(name: &str, a: ActName, inputs: Vec<StageInput>) -> StageNode {
        let intention = natural_intention(&a);
        StageNode::Act(ActInvocation {
            order: None,
            name: StageName::parse(name).unwrap(),
            act: a,
            intention,
            inputs,
            terms: BTreeMap::new(),
            resource_filter: None,
            edge_filter: None,
            properties: vec![],
            artifact_filter: vec![],
        })
    }

    /// **Two inputs in the SAME relation is malformed, and is refused rather than unioned.**
    ///
    /// `[added — 2026-08-14]` with the widening. Merging them is `CombineOp::Union` — a stage the
    /// caller declares, that shows up in the trace with its own `produced` count. Doing it inside
    /// one act's input list would be the same merge with no stage, no tally and nothing saying so.
    #[test]
    fn two_inputs_in_the_same_relation_are_refused_rather_than_merged() {
        let ids = |n: usize| IdSet {
            kind: IdKind::Resource,
            provenance: None,
            ids: (0..n).map(|_| Uuid::now_v7()).collect(),
        };
        let node = act_with_inputs(
            "hits",
            ActName::FindExact,
            vec![
                StageInput::Caller {
                    relation: StageRelation::Bound,
                    ids: ids(2),
                },
                StageInput::Caller {
                    relation: StageRelation::Bound,
                    ids: ids(3),
                },
            ],
        );
        let result = validate(&plan(vec![node], vec!["hits"]));
        let refusals = result.expect_err("two bounds on one stage is malformed");
        assert!(
            refusals
                .iter()
                .any(|e| e.reason == RefusalReason::DuplicateInputRelation),
            "expected `duplicate_input_relation`; got {refusals:?}"
        );
    }

    /// **One seed and one bound on the same stage is WELL-FORMED**, which is the whole point of the
    /// widening — and the assertion that keeps the duplicate check above from being written as
    /// "at most one input" by accident.
    #[test]
    fn a_seed_and_a_bound_on_one_stage_are_not_a_duplicate() {
        let ids = IdSet {
            kind: IdKind::Resource,
            provenance: None,
            ids: vec![Uuid::now_v7()],
        };
        let node = act_with_inputs(
            "walk",
            ActName::FollowFrom,
            vec![
                StageInput::Caller {
                    relation: StageRelation::Seed,
                    ids: ids.clone(),
                },
                StageInput::Caller {
                    relation: StageRelation::Bound,
                    ids,
                },
            ],
        );
        let result = validate(&plan(vec![node], vec!["walk"]));
        // This asserts the ABSENCE of the duplicate refusal rather than success, so that it holds
        // whether or not `follow-from` is refused for some other reason. Naming the reason is what
        // makes it survive those other refusals retiring — and two of them since have.
        //
        // `[corrected — 2026-08-15]` The list of "other reasons" here read *"it is absent from
        // `CALLABLE_FRAGMENTS` and declares `accepts_bounds: []`"*, and **both halves stopped being
        // true on 2026-08-14**: `query_follow_from` entered `CALLABLE_FRAGMENTS`, and the act
        // declares `accepts_bounds: vec![IdKind::Resource]` — the bounded walk `20260814000030`
        // built. The `if let Err` below is what let the prose rot silently: the test passes
        // identically whether the plan validates or not, so nothing ever re-read the reasons it
        // claimed. The shape is left as it stands — the assertion is about one refusal's absence,
        // not about the plan's overall verdict — with the stale justification repaired rather than
        // deleted, since it is the part a reader trusts.
        if let Err(refusals) = result {
            assert!(
                !refusals
                    .iter()
                    .any(|e| e.reason == RefusalReason::DuplicateInputRelation),
                "a seed and a bound are two relations, not a duplicate; got {refusals:?}"
            );
        }
    }

    fn act_with_relation(
        name: &str,
        a: ActName,
        input: Option<StageInput>,
        relation: StageRelation,
    ) -> StageNode {
        let input = input.map(|i| match i {
            StageInput::Caller { ids, .. } => StageInput::Caller { relation, ids },
            StageInput::Upstream { stage, .. } => StageInput::Upstream { relation, stage },
        });
        let intention = natural_intention(&a);
        StageNode::Act(ActInvocation {
            order: None,
            name: StageName::parse(name).unwrap(),
            act: a,
            intention,
            inputs: input.into_iter().collect(),
            terms: BTreeMap::new(),
            resource_filter: None,
            edge_filter: None,
            properties: vec![],
            artifact_filter: vec![],
        })
    }

    /// The intention an act needs to be well-formed: a question for the find acts, nothing for the
    /// rest. The sibling of [`natural_relation`], and it exists for the same reason — a helper that
    /// built every act WITHOUT one would make `MissingIntention` join the finding in every test
    /// about something else, exactly as a wrong relation would.
    ///
    /// `[2026-08-12]` Replaces the `plan_with_intention` helper, which threaded one question onto
    /// the composition for the whole plan. Spec ⟨7⟩ moved the field onto the stage, so supplying it
    /// is now the act builder's job.
    fn natural_intention(a: &ActName) -> Option<Intention> {
        matches!(
            a,
            ActName::FindExact
                | ActName::FindAboutAnywhere
                | ActName::FindAboutWithin
                | ActName::Survey
        )
        .then(|| Intention {
            query: "q".to_string(),
            embedding: None,
        })
    }

    /// A find act carrying NO question — for the tests that assert `MissingIntention`. Deliberately
    /// separate from [`act`], so a test that wants the refusal says so in the builder it calls
    /// rather than by mutating a plan after the fact.
    #[allow(dead_code)]
    fn act_without_intention(name: &str, a: ActName, input: Option<StageInput>) -> StageNode {
        match act(name, a, input) {
            StageNode::Act(mut inv) => {
                inv.intention = None;
                StageNode::Act(inv)
            }
            other => other,
        }
    }

    /// Strip the question from every act in a plan.
    ///
    /// `[2026-08-12]` Replaces `c.intention = None`, which was one assignment because there was one
    /// intention. **These two helpers are a translation of the old shape, and they flatten a
    /// distinction that now exists:** with the question per stage, a plan may have SOME stages
    /// carrying one, which is neither "threaded" nor "absent" and is what the new tests in
    /// `shape.rs` cover directly. Used here so the incumbent tests keep asserting what they always
    /// asserted, with no silent change of subject.
    fn clear_intentions(c: &mut Composition) {
        for node in &mut c.stages {
            if let StageNode::Act(inv) = node {
                inv.intention = None;
            }
        }
    }

    /// Give every act in a plan the same question — the old envelope semantics, stated explicitly
    /// rather than implied by the type. See [`clear_intentions`] for why these exist.
    fn set_intentions(c: &mut Composition, query: &str) {
        for node in &mut c.stages {
            if let StageNode::Act(inv) = node {
                inv.intention = Some(Intention {
                    query: query.to_string(),
                    embedding: None,
                });
            }
        }
    }

    fn plan(stages: Vec<StageNode>, returns: Vec<&str>) -> Composition {
        plan_returning(
            stages,
            returns
                .into_iter()
                .map(|s| ReturnSpec {
                    stage: StageName::parse(s).unwrap(),
                    with: vec![],
                })
                .collect(),
        )
    }

    /// `[retained as an alias — 2026-08-12]` Was [`plan`] plus a composition-level question. Spec
    /// ⟨7⟩ moved the question onto each stage, where [`act`] now supplies it, so the two are the
    /// same function. Kept rather than sed-ed away at ~11 call sites because the NAME still says
    /// something true about those tests — they are the ones whose acts need a question — and a
    /// mechanical rename would bury that in the diff of a PR that is already large.
    fn plan_with_intention(stages: Vec<StageNode>, returns: Vec<&str>) -> Composition {
        plan(stages, returns)
    }

    fn plan_returning(stages: Vec<StageNode>, returns: Vec<ReturnSpec>) -> Composition {
        Composition {
            outcome: OutcomeDeclaration { returns },
            stages,
        }
    }

    /// A caller-supplied bound of `kind`, carrying **one** id, with region provenance where the
    /// kind requires it so the set is well-formed. The relation is a placeholder — [`act`]
    /// overwrites it with the one the act actually accepts.
    ///
    /// `[was `ids: vec![]` — 2026-08-09]` The empty list made every anchor-kind fixture here an
    /// UNEXECUTABLE plan that happened to validate: the compiler's `let [id] = ids.as_slice()`
    /// matches exactly one element, so zero fell to its `else` and refused fatally. Nothing noticed,
    /// because no test in this file compiles anything. When the cardinality check moved here the
    /// fixtures started failing, which is the check working — these tests assert *"this plan is
    /// legal"*, and it now means legal all the way down rather than legal until the next layer.
    ///
    /// Use [`anchor_ids`] where the CARDINALITY is the subject.
    fn caller_ids(kind: IdKind) -> StageInput {
        let provenance = if kind == IdKind::Region {
            Some(IdProvenance::Cogmap(CogmapId::new()))
        } else {
            None
        };
        StageInput::Caller {
            relation: StageRelation::Bound,
            ids: IdSet {
                kind,
                provenance,
                ids: vec![uuid::Uuid::now_v7()],
            },
        }
    }

    /// A caller-supplied anchor-kind set of a chosen SIZE — the cardinality is the subject, so it
    /// is a parameter rather than a fixture constant.
    fn anchor_ids(kind: IdKind, n: usize) -> StageInput {
        StageInput::Caller {
            relation: StageRelation::Bound,
            ids: IdSet {
                kind,
                provenance: None,
                ids: (0..n).map(|_| uuid::Uuid::now_v7()).collect(),
            },
        }
    }

    /// A caller-supplied RESOURCE bound of a chosen size — the size is the subject, so it is a
    /// parameter. Distinct from [`anchor_ids`], which exists for the anchor kinds whose
    /// CARDINALITY is refused for an unrelated reason; using that one here would confound the two.
    fn sized_resource_ids(n: usize) -> StageInput {
        StageInput::Caller {
            relation: StageRelation::Bound,
            ids: IdSet {
                kind: IdKind::Resource,
                provenance: None,
                ids: (0..n).map(|_| uuid::Uuid::now_v7()).collect(),
            },
        }
    }

    /// A find act carrying a question of the caller's choosing — for the tests whose subject is the
    /// question's LENGTH. [`act`] supplies a one-character question, which cannot express these.
    fn act_asking(name: &str, a: ActName, query: &str) -> StageNode {
        StageNode::Act(ActInvocation {
            order: None,
            name: StageName::parse(name).unwrap(),
            act: a,
            intention: Some(Intention {
                query: query.to_string(),
                embedding: None,
            }),
            inputs: vec![],
            terms: BTreeMap::new(),
            resource_filter: None,
            edge_filter: None,
            properties: vec![],
            artifact_filter: vec![],
        })
    }

    fn caller_ids_no_provenance(kind: IdKind) -> StageInput {
        StageInput::Caller {
            relation: StageRelation::Bound,
            ids: IdSet {
                kind,
                provenance: None,
                ids: vec![],
            },
        }
    }

    fn upstream(name: &str) -> Option<StageInput> {
        Some(StageInput::Upstream {
            relation: StageRelation::Bound,
            stage: StageName::parse(name).unwrap(),
        })
    }

    /// One stage over `a`, a threaded question, and a `returns` naming that stage — a composition
    /// with nothing in it but the minimum a plan needs to be well-formed. No terms, no filters, no
    /// predicates, and no input except where the act requires one — `find-about-within` gets a
    /// one-id resource bound, without which it is `missing_bound` — so nothing here can raise a
    /// refusal of its own and obscure the one under test.
    fn a_legal_single_stage_plan_over(a: ActName) -> Composition {
        let input = (a == ActName::FindAboutWithin).then(|| caller_ids(IdKind::Resource));
        plan_with_intention(vec![act("s", a, input)], vec!["s"])
    }

    /// **A `find-about-within` stage with no bound is refused, offline and at the server, and the
    /// refusal names both repairs.** The act is "a concept, plus a set to search inside"; without
    /// the set it would run as `find-about-anywhere`'s unscoped draw and report `answered`,
    /// `complete` for a question the caller scoped and the plan did not. `find-about-anywhere` is
    /// the exact unbounded equivalent, so the refusal names it beside adding a bound.
    ///
    /// One stage, a question, no inputs: nothing else is wrong with the plan, so the refusal is
    /// the only one either pass raises.
    #[test]
    fn a_find_about_within_stage_with_no_bound_is_refused_naming_both_repairs() {
        let c = plan_with_intention(vec![act("s", ActName::FindAboutWithin, None)], vec!["s"]);

        let offline = validate_shape(&c);
        let served = validate(&c).expect_err("an unbounded find-about-within must not run");
        for (door, refusals) in [("validate_shape", &offline), ("validate", &served)] {
            assert_eq!(
                refusals.len(),
                1,
                "{door}: the missing bound is this plan's one fault; got {refusals:?}"
            );
            let r = &refusals[0];
            assert_eq!(r.reason, RefusalReason::MissingBound, "{door}: {r:?}");
            assert_eq!(r.stage.as_ref(), Some(&stage("s")), "{door}: {r:?}");
            assert!(
                r.detail.contains("find-about-anywhere") && r.detail.contains("bound"),
                "{door}: the detail must name both repairs; got {:?}",
                r.detail
            );
        }
    }

    /// **The shape pass's `missing_bound` and the registry agree about which act needs a bound.**
    /// The shape pass names the act rather than reading its declaration (it may not consult the
    /// registry), so this is what keeps the two from drifting: over every declared act, an
    /// unbounded single stage carrying a question is refused `missing_bound` exactly when the act
    /// is `find-about-within`, which declares bounds it accepts and no seeds; and
    /// `find-about-anywhere`, the refusal's named repair, declares no bounds at all.
    #[test]
    fn missing_bound_fires_for_exactly_the_registry_act_that_searches_inside_a_set() {
        use crate::types::query::registry::{declaration, search_family};

        for d in search_family() {
            let mut c = plan(vec![act("s", d.name.clone(), None)], vec!["s"]);
            set_intentions(&mut c, "q");
            let refused = validate_shape(&c)
                .iter()
                .any(|r| r.reason == RefusalReason::MissingBound);
            assert_eq!(
                refused,
                d.name == ActName::FindAboutWithin,
                "{:?}: missing_bound fired = {refused}",
                d.name
            );
        }

        let within = declaration(&ActName::FindAboutWithin).expect("find-about-within is declared");
        assert!(
            !within.accepts_bounds.is_empty() && within.accepts_seeds.is_empty(),
            "find-about-within narrows within a set and grows from none: {within:?}"
        );
        let anywhere =
            declaration(&ActName::FindAboutAnywhere).expect("find-about-anywhere is declared");
        assert!(
            anywhere.accepts_bounds.is_empty(),
            "the refusal names find-about-anywhere as the unbounded ask, so it must take no bound: \
             {anywhere:?}"
        );
    }

    /// **A seed is not a bound.** A seed grows from a set and a bound narrows to one, so a
    /// `find-about-within` stage whose only input is a seed has no set to search inside: the shape
    /// pass refuses it `missing_bound`, and the capability pass, which reads the act's empty
    /// `accepts_seeds`, refuses the seed itself `unsupported_seed_kind`. Both are true.
    #[test]
    fn a_seed_only_find_about_within_is_refused_for_its_missing_bound_and_its_seed() {
        let c = plan_with_intention(
            vec![act_with_relation(
                "s",
                ActName::FindAboutWithin,
                Some(caller_ids(IdKind::Resource)),
                StageRelation::Seed,
            )],
            vec!["s"],
        );
        let offline = validate_shape(&c);
        assert!(
            offline
                .iter()
                .any(|r| r.reason == RefusalReason::MissingBound),
            "the shape pass does not count a seed as a bound: {offline:?}"
        );
        let served = validate(&c).expect_err("a seed-only find-about-within must not run");
        for reason in [
            RefusalReason::MissingBound,
            RefusalReason::UnsupportedSeedKind,
        ] {
            assert!(
                served.iter().any(|r| r.reason == reason),
                "expected {reason:?}; got {served:?}"
            );
        }
    }

    /// The bite's other half: the same stage carrying a bound — caller-supplied of every kind the
    /// act accepts, or piped from an upstream stage — raises no `MissingBound`, and validates.
    #[test]
    fn a_bound_find_about_within_stage_is_not_refused_for_its_bound() {
        let caller_bound = |kind: IdKind| {
            plan_with_intention(
                vec![act("s", ActName::FindAboutWithin, Some(caller_ids(kind)))],
                vec!["s"],
            )
        };
        let piped = plan_with_intention(
            vec![
                act("hits", ActName::FindExact, None),
                act("s", ActName::FindAboutWithin, upstream("hits")),
            ],
            vec!["s"],
        );
        for (label, c) in [
            ("resource bound", caller_bound(IdKind::Resource)),
            ("context bound", caller_bound(IdKind::Context)),
            ("cogmap bound", caller_bound(IdKind::Cogmap)),
            ("upstream bound", piped),
        ] {
            assert!(
                validate_shape(&c).is_empty(),
                "{label}: {:?}",
                validate_shape(&c)
            );
            validate(&c).unwrap_or_else(|rs| panic!("{label} must validate; got {rs:?}"));
        }
    }

    /// A predicate on the TOMBSTONE — `ActInvocation::properties`, which every act refuses.
    fn plan_with_property(key: &str, op: PropertyOp) -> Composition {
        let mut node = act("s", ActName::FindExact, Some(caller_ids(IdKind::Resource)));
        if let StageNode::Act(a) = &mut node {
            a.properties.push(PropertyPredicate {
                key: key.to_string(),
                op,
            });
        }
        plan_with_intention(vec![node], vec!["s"])
    }

    /// A resource filter on the one act that applies it, piped into a returnable find act.
    ///
    /// The sink is not decoration: a selection orders nothing, so returning it directly is
    /// `StageNotReturnable` and every assertion below would pass for the wrong reason.
    fn selection_plan(f: ResourceFilter) -> Composition {
        let mut node = act("sel", ActName::FindResourcesWith, None);
        if let StageNode::Act(a) = &mut node {
            a.resource_filter = Some(f);
        }
        let mut sink = act("hits", ActName::FindExact, None);
        if let StageNode::Act(a) = &mut sink {
            a.inputs = vec![StageInput::Upstream {
                relation: StageRelation::Bound,
                stage: StageName::parse("sel").unwrap(),
            }];
        }
        plan(vec![node, sink], vec!["hits"])
    }

    /// A predicate in the RESOURCE CONTAINER, on the one act that applies it.
    fn selection_with_properties(props: Vec<PropertyPredicate>) -> Composition {
        selection_plan(ResourceFilter {
            properties: props,
            ..Default::default()
        })
    }

    // ---- Task 6: topology -------------------------------------------------------------------

    #[test]
    fn a_cycle_is_refused_rather_than_compiled() {
        // A query over a graph must itself be acyclic. Both `find-exact` acts are reachable, so the
        // only thing wrong here is the cycle.
        //
        // The subject has now made a round trip, which is worth recording rather than quietly
        // arriving back where it started: this was `find-exact`, moved to `follow-from` at beat B
        // because `search_exact` was then absent from `CALLABLE_FRAGMENTS`, and moved back when the
        // two placeholder rows were dropped and `follow-from` became the unreachable one. The rule
        // that decided it both times is the same — a cycle test needs a REACHABLE act, or the
        // reachability refusal joins the finding and `is_err()` stops meaning "the cycle".
        let c = plan_with_intention(
            vec![
                act("a", ActName::FindExact, upstream("b")),
                act("b", ActName::FindExact, upstream("a")),
            ],
            vec!["a"],
        );
        let errs = validate(&c).unwrap_err();
        assert!(
            errs.iter().any(|e| e.detail.contains("cycle")),
            "got: {errs:?}"
        );
    }

    #[test]
    fn a_reference_to_an_undeclared_stage_is_refused() {
        // A reachable act and a threaded question, so the dangling reference is the ONE refusal —
        // which is what the exact count below is asserting.
        let c = plan_with_intention(
            vec![act("hits", ActName::FindExact, upstream("ghost"))],
            vec!["hits"],
        );
        let errs = validate(&c).unwrap_err();
        assert_eq!(errs.len(), 1);
        assert_eq!(errs[0].stage.as_ref().unwrap().as_str(), "hits");
    }

    #[test]
    fn two_stages_may_not_share_a_name() {
        let c = plan(
            vec![
                act("hits", ActName::FindExact, None),
                act("hits", ActName::FindAboutAnywhere, None),
            ],
            vec!["hits"],
        );
        assert!(
            validate(&c).is_err(),
            "a duplicate name makes every reference ambiguous"
        );
    }

    #[test]
    fn a_returns_entry_naming_no_stage_is_refused() {
        let c = plan(vec![act("hits", ActName::FindExact, None)], vec!["ghost"]);
        assert!(validate(&c).is_err());
    }

    #[test]
    fn a_combinator_with_one_input_is_refused() {
        // One input is not a combination. Admitting it would let a plan express a no-op node that
        // reads as a merge.
        //
        // A reachable act, so the act contributes no refusal of its own. Note what this `is_err()`
        // still cannot separate, which predates the reachability flip: naming a combinator in
        // `returns` is itself refused (`CombinatorNotReturnable`), so the arity check is not the
        // only thing holding this assertion up.
        let c = plan_with_intention(
            vec![
                act(
                    "hits",
                    ActName::FindExact,
                    Some(caller_ids(IdKind::Resource)),
                ),
                StageNode::Combine(CombineNode {
                    name: StageName::parse("both").unwrap(),
                    op: CombineOp::Union,
                    inputs: vec![StageName::parse("hits").unwrap()],
                }),
            ],
            vec!["both"],
        );
        assert!(validate(&c).is_err());
    }

    #[test]
    fn every_refusal_is_reported_not_just_the_first() {
        // A caller repairing a plan should see all of it. Returning the first turns one round trip
        // into N. `find-exact` is reachable and the question is threaded, so the two findings are
        // exactly the dangling ref and the bad return — nothing else.
        let c = plan_with_intention(
            vec![act("hits", ActName::FindExact, upstream("ghost"))],
            vec!["also_missing"],
        );
        let errs = validate(&c).unwrap_err();
        assert!(
            errs.len() >= 2,
            "expected the dangling ref AND the bad return; got: {errs:?}"
        );
    }

    #[test]
    fn a_valid_plan_comes_back_in_dependency_order() {
        // `find-exact` → `find-about-within`: two reachable acts, resource→resource, and
        // `find-about-within` accepts a resource bound — so the plan is fully legal and the
        // topological order is the only thing under test.
        let c = plan_with_intention(
            vec![
                act("narrowed", ActName::FindAboutWithin, upstream("hits")),
                act(
                    "hits",
                    ActName::FindExact,
                    Some(caller_ids(IdKind::Resource)),
                ),
            ],
            vec!["narrowed"],
        );
        let v = validate(&c).expect("plan is legal");
        let names: Vec<&str> = v.ordered().iter().map(|n| n.name().as_str()).collect();
        assert_eq!(
            names,
            vec!["hits", "narrowed"],
            "declaration order is not execution order"
        );
    }

    // ---- Task 7: declaration-driven refusals ------------------------------------------------

    #[test]
    fn a_kind_the_act_does_not_accept_is_refused_against_the_registry() {
        // `[retired — 2026-08-16]` This test piped survey→find-exact to assert
        // `UnsupportedBoundKind`, because survey produced `Region` and find-exact does not accept
        // `Region` bounds. Survey now produces `Resource` (the ratified ⟨3⟩ redesign), and
        // find-exact accepts `Resource` — so the kind mismatch is gone. No act in the registry
        // today produces a kind another act does not accept, so the `UnsupportedBoundKind` refusal
        // is unexercisable by a kind-changing hop. The refusal path still exists (the validate
        // layer checks it); it just has no live subject. Kept as a retirement note rather than
        // deleted, because the category-error refusal is a property that should be witnessed again
        // if a future act reintroduces a kind mismatch.
        //
        // What this test DOES now: confirms survey→find-exact is a VALID pipe (resource→resource),
        // which is the natural agent flow the redesign enabled. Both stages need intentions; the
        // plan refuses on `MissingIntention`, not on a kind mismatch.
        let c = plan(
            vec![
                act("shape", ActName::Survey, Some(caller_ids(IdKind::Cogmap))),
                act("hits", ActName::FindExact, upstream("shape")),
            ],
            vec!["hits"],
        );
        // Survey now produces resources, which find-exact accepts — so this plan validates clean.
        // The `UnsupportedBoundKind` refusal is unexercisable here because there is no kind
        // mismatch. This assertion confirms that: the plan is accepted, not refused.
        validate(&c).expect("survey->find-exact is a valid resource->resource pipe now");
    }

    /// A cogmap/context bound is served by the fragments' `(table, id)` ANCHOR PAIR, which holds
    /// exactly one id — so a set of any other size is refused, and it is refused HERE.
    ///
    /// `[moved from the compiler — 2026-08-09, Pete]` The compiler was the first thing to notice,
    /// and it noticed by returning `Err`, which aborts the WHOLE composition: a healthy `find-exact`
    /// stage beside a two-context `find-about-within` lost both. That is the same defect the
    /// per-stage embedding refusal removed one layer up, and the repair is not a second runtime
    /// refusal — the cardinality is a STATIC property of the plan, decidable with no database, so
    /// it belongs in the 400 alongside every other refusal.
    #[test]
    fn a_multi_id_anchor_bound_is_refused_here_rather_than_costing_the_whole_composition() {
        // `find-exact` throughout: it is reachable and declares `accepts_bounds: [Resource,
        // Context, Cogmap]`, so with the question threaded the only thing under test is the
        // cardinality. A reachable act is what the `ok` assertion below needs — an unreachable one
        // would earn a refusal of its own and the innocent stage would no longer be innocent.
        let c = plan_with_intention(
            vec![
                act(
                    "ok",
                    ActName::FindExact,
                    Some(anchor_ids(IdKind::Cogmap, 1)),
                ),
                act(
                    "scoped",
                    ActName::FindExact,
                    Some(anchor_ids(IdKind::Context, 2)),
                ),
            ],
            vec!["ok", "scoped"],
        );
        let errs = validate(&c).unwrap_err();
        let anchor: Vec<&PlanRefusal> = errs
            .iter()
            .filter(|e| e.reason == RefusalReason::AnchorTakesOneId)
            .collect();
        assert_eq!(anchor.len(), 1, "got: {errs:?}");
        assert_eq!(
            anchor[0].stage.as_ref().map(|s| s.as_str()),
            Some("scoped"),
            "the refusal names the stage that earned it, not the composition"
        );
        assert!(
            !errs
                .iter()
                .any(|e| e.stage.as_ref().is_some_and(|s| s.as_str() == "ok")),
            "the innocent stage must not be refused for its neighbour's mistake: {errs:?}"
        );
    }

    /// The boundary, so the check above is about CARDINALITY and not about anchors being unwelcome.
    #[test]
    fn a_single_id_anchor_bound_is_exactly_what_the_slot_holds_and_validates() {
        let c = plan_with_intention(
            vec![act(
                "scoped",
                ActName::FindExact,
                Some(anchor_ids(IdKind::Context, 1)),
            )],
            vec!["scoped"],
        );
        assert!(validate(&c).is_ok(), "got: {:?}", validate(&c).unwrap_err());
    }

    /// **Zero is not "unbounded" here, and that is the trap this arm exists for.**
    ///
    /// For a resource ARRAY, empty means bounded-to-nothing and NULL means unbounded — a
    /// distinction the fragments carry and this surface depends on. An anchor has no such pair: the
    /// slot holds one id or the stage is unscoped, so an empty anchor set is a caller who asked to
    /// scope to a set of contexts and named none. Admitting it would silently drop the scope and
    /// answer the unscoped question instead.
    #[test]
    fn an_empty_anchor_set_is_refused_rather_than_read_as_unscoped() {
        let c = plan_with_intention(
            vec![act(
                "scoped",
                ActName::FindExact,
                Some(anchor_ids(IdKind::Context, 0)),
            )],
            vec!["scoped"],
        );
        let errs = validate(&c).unwrap_err();
        assert!(
            errs.iter()
                .any(|e| e.reason == RefusalReason::AnchorTakesOneId),
            "got: {errs:?}"
        );
    }

    /// **The two anchor arms sit on opposite sides of the seam, and only this pins which.**
    ///
    /// `[added — 2026-08-12, Pete's ruling]` `AnchorTakesOneId` is raised from both modules, so the
    /// seam guard — which counts per module and sees ONE site in each — cannot tell whether the
    /// arms are the right way round. The classification is the ruling: naming nothing to scope to
    /// is malformed against every door there will ever be, while "the pair holds one id" is a fact
    /// about TODAY's fragments that an `anchor_ids uuid[]` retires. A client running
    /// `validate_shape` against a newer server must therefore still refuse the empty set and must
    /// NOT refuse the many-id one.
    ///
    /// Both remain refusals of `validate`, which the two tests above assert; what moves is only
    /// which pass raises them.
    #[test]
    fn shape_refuses_an_empty_anchor_and_leaves_the_multi_id_one_to_capability() {
        let empty = plan_with_intention(
            vec![act(
                "scoped",
                ActName::FindExact,
                Some(anchor_ids(IdKind::Context, 0)),
            )],
            vec!["scoped"],
        );
        assert!(
            validate_shape(&empty)
                .iter()
                .any(|e| e.reason == RefusalReason::AnchorTakesOneId),
            "an anchor naming nothing is malformed whatever the fragments hold, so the shape \
             pass must raise it: {:?}",
            validate_shape(&empty)
        );

        let many = plan_with_intention(
            vec![act(
                "scoped",
                ActName::FindExact,
                Some(anchor_ids(IdKind::Context, 2)),
            )],
            vec!["scoped"],
        );
        assert!(
            !validate_shape(&many)
                .iter()
                .any(|e| e.reason == RefusalReason::AnchorTakesOneId),
            "the one-id anchor slot is this door's fragment shape, not the contract's — a stale \
             client must not refuse a plan a widened server would run: {:?}",
            validate_shape(&many)
        );
        assert!(
            validate(&many)
                .unwrap_err()
                .iter()
                .any(|e| e.reason == RefusalReason::AnchorTakesOneId),
            "and the full validator must still refuse it against THIS server"
        );
    }

    /// A negative paging term is the CALLER's error and is refused here — not carried into the
    /// statement to come back as a 500.
    #[test]
    fn a_negative_paging_term_is_refused_rather_than_handed_to_postgres() {
        for term in [BoundTerm::Limit, BoundTerm::Offset] {
            let mut node = act("hits", ActName::FindExact, None);
            if let StageNode::Act(a) = &mut node {
                a.terms.insert(term, -1);
            }
            let c = plan_with_intention(vec![node], vec!["hits"]);
            let errs = validate(&c).unwrap_err();
            assert!(
                errs.iter()
                    .any(|e| e.reason == RefusalReason::BoundTermNotApplicable),
                "{term:?} = -1 must refuse; got: {errs:?}"
            );
        }
    }

    /// The fragments' paging slots are `int`. A value above that range is not a large page — it is
    /// one the mechanic cannot express, and clamping it silently would answer a different question.
    #[test]
    fn a_paging_term_beyond_the_slots_range_is_refused_rather_than_truncated() {
        let mut node = act("hits", ActName::FindExact, None);
        if let StageNode::Act(a) = &mut node {
            a.terms.insert(BoundTerm::Offset, 3_000_000_000);
        }
        let c = plan_with_intention(vec![node], vec!["hits"]);
        let errs = validate(&c).unwrap_err();
        assert!(errs
            .iter()
            .any(|e| e.reason == RefusalReason::BoundTermNotApplicable));
    }

    /// A stage answers once. Two `returns` entries naming it duplicated every row while its tally
    /// still said one, and only the LAST entry's `with` survived.
    #[test]
    fn a_stage_named_twice_in_returns_is_refused_rather_than_answered_twice() {
        let c = Composition {
            outcome: OutcomeDeclaration {
                returns: vec![
                    ReturnSpec {
                        stage: StageName::parse("hits").unwrap(),
                        with: vec![],
                    },
                    ReturnSpec {
                        stage: StageName::parse("hits").unwrap(),
                        with: vec![ResourceSection::OpenMeta],
                    },
                ],
            },
            stages: vec![act("hits", ActName::FindExact, None)],
        };
        let errs = validate(&c).unwrap_err();
        assert!(
            errs.iter()
                .any(|e| e.reason == RefusalReason::DuplicateReturnStage),
            "got: {errs:?}"
        );
    }

    /// A composition with no stages asks nothing, and the compiler's fallback should never be the
    /// thing that catches it.
    #[test]
    fn a_composition_with_no_stages_is_refused() {
        let c = Composition {
            outcome: OutcomeDeclaration { returns: vec![] },
            stages: vec![],
        };
        let errs = validate(&c).unwrap_err();
        assert!(
            errs.iter().any(|e| e.reason == RefusalReason::NoStages),
            "got: {errs:?}"
        );
    }

    /// The ceiling the floor never had — and the property that makes it worth having is that it
    /// costs nothing to raise: no declaration is read, no order is computed, and through
    /// `query_read::prepare` no embedding is paid for.
    #[test]
    fn a_composition_above_the_stage_cap_is_refused() {
        let over: Vec<StageNode> = (0..=MAX_STAGES)
            .map(|i| {
                act(
                    &format!("s{i}"),
                    ActName::FindExact,
                    Some(caller_ids(IdKind::Resource)),
                )
            })
            .collect();
        let c = plan_with_intention(over, vec!["s0"]);
        let errs = validate(&c).unwrap_err();

        // Composition-level, like no-stages — the excess belongs to no single stage.
        assert!(
            errs.iter()
                .any(|e| e.reason == RefusalReason::TooManyStages && e.stage.is_none()),
            "got: {errs:?}"
        );

        // **The refusal list does not grow with the plan.** That is the bound one level up: an
        // over-cap plan must not answer with an over-cap 400 body, which is the same unbounded
        // response this cap exists to close. The shape pass returns here rather than walking on.
        assert_eq!(
            errs.len(),
            1,
            "an over-cap plan answers with the cap alone; got: {errs:?}"
        );
    }

    /// Exactly at the cap is admitted. The bound is `>`, not `>=`, and a test that only ever sends
    /// an over-cap plan cannot tell those apart — it passes against a cap off by one in the
    /// direction that refuses work the contract publishes as legal.
    #[test]
    fn a_composition_exactly_at_the_stage_cap_is_not_refused_for_its_size() {
        let at: Vec<StageNode> = (0..MAX_STAGES)
            .map(|i| {
                act(
                    &format!("s{i}"),
                    ActName::FindExact,
                    Some(caller_ids(IdKind::Resource)),
                )
            })
            .collect();
        let c = plan_with_intention(at, vec!["s0"]);
        let size_refusals = validate(&c)
            .err()
            .into_iter()
            .flatten()
            .filter(|e| e.reason == RefusalReason::TooManyStages)
            .count();
        assert_eq!(
            size_refusals, 0,
            "MAX_STAGES stages is at the cap, not over"
        );
    }

    /// The cap the shape pass enforces and the cap the contract publishes are one number.
    ///
    /// `max_items` is what makes raising the refusal in the shape pass legal at all — a client may
    /// refuse what the CONTRACT forbids, never what one deployment chose. Two literals could drift
    /// silently: the enforced cap would tighten while `openapi.json` kept promising the old one, and
    /// the refusal would stop being a contract fact without a single test going red.
    #[cfg(feature = "web-api")]
    #[test]
    fn the_published_ceiling_is_the_enforced_one() {
        use utoipa::PartialSchema;
        let schema = serde_json::to_value(Composition::schema()).expect("Composition has a schema");
        let published = schema
            .pointer("/properties/stages/maxItems")
            .and_then(serde_json::Value::as_u64)
            .expect("`Composition::stages` publishes a `maxItems`");
        assert_eq!(published as usize, MAX_STAGES);
    }

    // ── The other two declaration bounds — same family, same three assertions each ──────────────
    //
    // `[added — 2026-08-28]` `TooManyStages` opened a family, and these two join it: a bound on
    // what a request may DECLARE is published on the contract and refused in the shape pass, so a
    // caller learns it costs nothing and learns it offline. Each gets the same trio the stage cap
    // has — over, exactly at, and published-equals-enforced — because the middle one is what
    // catches an off-by-one in the direction that refuses work the contract calls legal.

    /// A question longer than the contract admits is refused, and the refusal names the stage.
    ///
    /// Per-stage rather than composition-level, unlike the stage cap: the excess belongs to the
    /// stage that declared it, and a plan with two long questions should be repairable in one pass.
    #[test]
    fn a_question_above_the_byte_cap_is_refused() {
        let long = "x".repeat(MAX_INTENTION_QUERY_BYTES + 1);
        let c = plan_with_intention(
            vec![act_asking("s", ActName::FindAboutAnywhere, &long)],
            vec!["s"],
        );
        let errs = validate(&c).unwrap_err();
        assert!(
            errs.iter()
                .any(|e| e.reason == RefusalReason::IntentionTooLong
                    && e.stage.as_ref().is_some_and(|n| n.as_str() == "s")),
            "got: {errs:?}"
        );
    }

    /// Exactly at the cap is admitted. The bound is `>`, not `>=`.
    #[test]
    fn a_question_exactly_at_the_byte_cap_is_not_refused_for_its_length() {
        let at = "x".repeat(MAX_INTENTION_QUERY_BYTES);
        let c = plan_with_intention(
            vec![act_asking("s", ActName::FindAboutAnywhere, &at)],
            vec!["s"],
        );
        let refused = validate(&c)
            .err()
            .into_iter()
            .flatten()
            .filter(|e| e.reason == RefusalReason::IntentionTooLong)
            .count();
        assert_eq!(refused, 0, "MAX_INTENTION_QUERY_BYTES bytes is at the cap");
    }

    /// **The cap counts bytes; the contract publishes a character count.** Held explicitly rather
    /// than left as a comment, because the two agree only on ASCII and a reader who assumes they
    /// are the same number would be wrong in a way nothing else here would catch.
    ///
    /// The direction is what makes the divergence safe: a multi-byte question can be refused while
    /// still inside the published `maxLength`, never the reverse — so a stale client that trusts
    /// the contract under-refuses, which is the only direction the shape pass tolerates.
    #[test]
    fn the_byte_cap_binds_before_the_published_character_count_on_multibyte_text() {
        // Three bytes each, so `MAX_INTENTION_QUERY_BYTES / 3 + 1` characters is over the byte cap
        // while being far under the same number of characters.
        let multibyte = "\u{4f60}".repeat(MAX_INTENTION_QUERY_BYTES / 3 + 1);
        assert!(
            multibyte.chars().count() <= MAX_INTENTION_QUERY_BYTES,
            "the fixture must be legal by the PUBLISHED character count, or it proves nothing"
        );
        assert!(multibyte.len() > MAX_INTENTION_QUERY_BYTES);
        let c = plan_with_intention(
            vec![act_asking("s", ActName::FindAboutAnywhere, &multibyte)],
            vec!["s"],
        );
        let errs = validate(&c).unwrap_err();
        assert!(
            errs.iter()
                .any(|e| e.reason == RefusalReason::IntentionTooLong),
            "got: {errs:?}"
        );
    }

    /// The cap the shape pass enforces and the length the contract publishes are one number.
    #[cfg(feature = "web-api")]
    #[test]
    fn the_published_question_length_is_the_enforced_one() {
        use utoipa::PartialSchema;
        let schema = serde_json::to_value(Intention::schema()).expect("Intention has a schema");
        let published = schema
            .pointer("/properties/query/maxLength")
            .and_then(serde_json::Value::as_u64)
            .expect("`Intention::query` publishes a `maxLength`");
        assert_eq!(published as usize, MAX_INTENTION_QUERY_BYTES);
    }

    /// The vector dimension is published as BOTH bounds, because the check is an equality.
    ///
    /// `[added — 2026-08-28, found in review]` The other members of this family publish a maximum
    /// because they enforce a maximum. This one enforced `!=` while publishing only `max_items`, so
    /// a 384-float vector cleared every generated client and was refused by the server — the exact
    /// asymmetry the shape pass exists to remove. Asserting only the max would have stayed green
    /// through that bug, so both halves are asserted here.
    #[cfg(feature = "web-api")]
    #[test]
    fn the_published_vector_dimension_is_published_as_an_equality() {
        use utoipa::PartialSchema;
        let schema = serde_json::to_value(Intention::schema()).expect("Intention has a schema");
        let max = schema
            .pointer("/properties/embedding/maxItems")
            .and_then(serde_json::Value::as_u64)
            .expect("`Intention::embedding` publishes a `maxItems`");
        let min = schema
            .pointer("/properties/embedding/minItems")
            .and_then(serde_json::Value::as_u64)
            .expect("`Intention::embedding` publishes a `minItems`");
        assert_eq!(max as usize, MAX_EMBEDDING_DIM);
        assert_eq!(min as usize, MAX_EMBEDDING_DIM);
    }

    /// Every narrowing list publishes the one cap the shape pass enforces on all three.
    ///
    /// `[added — 2026-08-28, found in review]` The MCP door already pinned these three; the
    /// `web-api` door pinned none, so a utoipa-side divergence was caught only by `openapi-check` —
    /// which compares the file to a regeneration of itself, never the published number to the
    /// constant. A cap raised in `filter.rs` and not in the attribute would have stayed green.
    #[cfg(feature = "web-api")]
    #[test]
    fn the_published_filter_value_ceilings_are_the_enforced_one() {
        use utoipa::PartialSchema;
        let resource =
            serde_json::to_value(ResourceFilter::schema()).expect("ResourceFilter has a schema");
        let edge = serde_json::to_value(EdgeFilter::schema()).expect("EdgeFilter has a schema");
        for (schema, ptr, what) in [
            (&resource, "/properties/doc_type/maxItems", "doc_type"),
            (&resource, "/properties/tags/maxItems", "tags"),
            (&edge, "/properties/labels/maxItems", "labels"),
        ] {
            let published = schema
                .pointer(ptr)
                .and_then(serde_json::Value::as_u64)
                .unwrap_or_else(|| panic!("`{what}` publishes a `maxItems`"));
            assert_eq!(published as usize, MAX_FILTER_VALUES, "{what}");
        }
    }

    /// The property-value size bounds are published in the operator's schema description, as the
    /// numbers the shape pass enforces. JSON Schema has no keyword for a value's serialized size,
    /// so the description is where the contract carries them, and this keeps it from drifting
    /// from the constants.
    #[cfg(feature = "web-api")]
    #[test]
    fn the_published_property_value_bounds_are_the_enforced_ones() {
        use utoipa::PartialSchema;
        let schema = serde_json::to_string(&PropertyOp::schema()).expect("PropertyOp has a schema");
        for (bound, what) in [
            (MAX_PROPERTY_VALUE_BYTES, "per-value"),
            (MAX_COMPOSITION_PROPERTY_VALUE_BYTES, "composition"),
        ] {
            assert_eq!(
                schema.matches(&format!("{bound}")).count(),
                2,
                "the {what} bound {bound} must be published on both `contains` and `compare`"
            );
        }
    }

    /// Every key `RESOURCE_COLUMN_FIELDS` refuses is named in `column_not_a_property`'s published
    /// description. The shape pass raises it offline, in `--check`, so the published contract must
    /// say which keys it covers; a key added to the list alone would refuse a plan the published
    /// contract admits.
    #[cfg(feature = "web-api")]
    #[test]
    fn the_published_column_fields_are_the_refused_ones() {
        use crate::types::query::filter::RESOURCE_COLUMN_FIELDS;
        use utoipa::PartialSchema;
        // The `oneOf` arm whose `enum` is exactly this reason, read by structure, never by text.
        fn arm(v: &serde_json::Value) -> Option<&serde_json::Value> {
            if v.get("enum") == Some(&serde_json::json!(["column_not_a_property"])) {
                return Some(v);
            }
            match v {
                serde_json::Value::Object(m) => m.values().find_map(arm),
                serde_json::Value::Array(a) => a.iter().find_map(arm),
                _ => None,
            }
        }
        let schema =
            serde_json::to_value(RefusalReason::schema()).expect("RefusalReason has a schema");
        let description = arm(&schema)
            .and_then(|a| a["description"].as_str())
            .expect("`column_not_a_property` is published with a description");
        for (field, _) in RESOURCE_COLUMN_FIELDS
            .iter()
            .chain(crate::types::query::filter::EDGE_COLUMN_FIELDS)
        {
            assert!(
                description.contains(&format!("`{field}`")),
                "`{field}` is refused but not named in the published description: {description}"
            );
        }
    }

    /// The node cap, the text budget, and the search door's caps are published as the numbers
    /// enforced: in `PropertyOp`'s and `RefusalReason`'s descriptions, and as `maxLength` /
    /// `maxItems` on `SearchParams`, which `reject_oversized_search` holds to these constants.
    #[cfg(feature = "web-api")]
    #[test]
    fn the_published_node_text_and_search_ceilings_are_the_enforced_ones() {
        use crate::types::api::SearchParams;
        use utoipa::PartialSchema;
        let op = serde_json::to_string(&PropertyOp::schema()).expect("PropertyOp has a schema");
        assert_eq!(
            op.matches(&format!("{MAX_PROPERTY_VALUE_NODES} nested"))
                .count(),
            2,
            "the node cap must be published on both `contains` and `compare`"
        );
        let reason =
            serde_json::to_string(&RefusalReason::schema()).expect("RefusalReason has a schema");
        assert!(reason.contains(&MAX_COMPOSITION_TEXT_BYTES.to_string()));

        let search =
            serde_json::to_value(SearchParams::schema()).expect("SearchParams has a schema");
        for (ptr, bound) in [
            ("/properties/query/maxLength", MAX_INTENTION_QUERY_BYTES),
            ("/properties/embedding/maxItems", MAX_EMBEDDING_DIM),
            ("/properties/bound_ids/maxItems", MAX_ID_SET_IDS),
            ("/properties/cogmap_ids/maxItems", MAX_ID_SET_IDS),
            ("/properties/doc_type/maxLength", MAX_FILTER_STRING_BYTES),
            ("/properties/context_ref/maxLength", MAX_FILTER_STRING_BYTES),
            (
                "/properties/search_config/maxLength",
                MAX_FILTER_STRING_BYTES,
            ),
        ] {
            let published = search
                .pointer(ptr)
                .and_then(serde_json::Value::as_u64)
                .unwrap_or_else(|| panic!("nothing published at `{ptr}`"));
            assert_eq!(published as usize, bound, "{ptr}");
        }
    }

    /// Every narrowing string's length cap is published on the `web-api` door as the number the
    /// shape pass enforces: `maxLength` on each scalar field, and the description on each list,
    /// whose items utoipa cannot constrain.
    #[cfg(feature = "web-api")]
    #[test]
    fn the_published_filter_string_ceilings_are_the_enforced_ones() {
        use utoipa::PartialSchema;
        let resource =
            serde_json::to_value(ResourceFilter::schema()).expect("ResourceFilter has a schema");
        let edge = serde_json::to_value(EdgeFilter::schema()).expect("EdgeFilter has a schema");
        let facet =
            serde_json::to_value(FacetPredicate::schema()).expect("FacetPredicate has a schema");
        let predicate = serde_json::to_value(PropertyPredicate::schema())
            .expect("PropertyPredicate has a schema");
        for (schema, ptr, bound) in [
            (
                &resource,
                "/properties/stage/maxLength",
                MAX_FILTER_STRING_BYTES,
            ),
            (
                &resource,
                "/properties/status/maxLength",
                MAX_FILTER_STRING_BYTES,
            ),
            (
                &resource,
                "/properties/owner/maxLength",
                MAX_FILTER_STRING_BYTES,
            ),
            (
                &resource,
                "/properties/title_contains/maxLength",
                MAX_TITLE_CONTAINS_BYTES,
            ),
            (&facet, "/properties/key/maxLength", MAX_FILTER_STRING_BYTES),
            (
                &facet,
                "/properties/value/maxLength",
                MAX_PROPERTY_VALUE_BYTES,
            ),
            (
                &predicate,
                "/properties/key/maxLength",
                MAX_FILTER_STRING_BYTES,
            ),
        ] {
            let published = schema
                .pointer(ptr)
                .and_then(serde_json::Value::as_u64)
                .unwrap_or_else(|| panic!("nothing published at `{ptr}`"));
            assert_eq!(published as usize, bound, "{ptr}");
        }
        for (schema, ptr) in [
            (&resource, "/properties/doc_type/description"),
            (&resource, "/properties/tags/description"),
            (&edge, "/properties/labels/description"),
        ] {
            let description = schema.pointer(ptr).and_then(serde_json::Value::as_str);
            assert!(
                description.is_some_and(|d| d
                    .replace('\n', " ")
                    .contains(&format!("at most {MAX_FILTER_STRING_BYTES} bytes"))),
                "`{ptr}` must publish the per-item cap; got {description:?}"
            );
        }
    }

    /// An id set larger than the contract admits is refused, and the refusal names the stage.
    #[test]
    fn an_id_set_above_the_cap_is_refused() {
        let c = plan_with_intention(
            vec![act(
                "s",
                ActName::FindExact,
                Some(sized_resource_ids(MAX_ID_SET_IDS + 1)),
            )],
            vec!["s"],
        );
        let errs = validate(&c).unwrap_err();
        assert!(
            errs.iter().any(|e| e.reason == RefusalReason::TooManyIds
                && e.stage.as_ref().is_some_and(|n| n.as_str() == "s")),
            "got: {errs:?}"
        );
    }

    /// Exactly at the cap is admitted. The bound is `>`, not `>=`.
    #[test]
    fn an_id_set_exactly_at_the_cap_is_not_refused_for_its_size() {
        let c = plan_with_intention(
            vec![act(
                "s",
                ActName::FindExact,
                Some(sized_resource_ids(MAX_ID_SET_IDS)),
            )],
            vec!["s"],
        );
        let refused = validate(&c)
            .err()
            .into_iter()
            .flatten()
            .filter(|e| e.reason == RefusalReason::TooManyIds)
            .count();
        assert_eq!(refused, 0, "MAX_ID_SET_IDS ids is at the cap, not over");
    }

    /// **The id cap does not retire the anchor's cardinality arm, and does not swallow it.**
    ///
    /// The two answer different questions and a caller must be told the right one: a two-id cogmap
    /// bound is *inside* the id cap and still refused, because today's fragments take an
    /// `(anchor_table, anchor_id)` pair. Were the anchor arm ever folded into this cap, that plan
    /// would validate and then fail somewhere with no vocabulary for why.
    #[test]
    fn a_small_anchor_set_still_meets_the_cardinality_arm_and_not_the_size_cap() {
        let c = plan_with_intention(
            vec![act(
                "s",
                ActName::FindAboutWithin,
                Some(anchor_ids(IdKind::Cogmap, 2)),
            )],
            vec!["s"],
        );
        let errs = validate(&c).unwrap_err();
        assert!(
            errs.iter()
                .any(|e| e.reason == RefusalReason::AnchorTakesOneId),
            "got: {errs:?}"
        );
        assert!(
            !errs.iter().any(|e| e.reason == RefusalReason::TooManyIds),
            "two ids is nowhere near the size cap; got: {errs:?}"
        );
    }

    /// A narrowing list above the cap is refused, and the refusal names WHICH list.
    ///
    /// `[added — 2026-08-28]` Three fields share one reason and one site, so the detail is the only
    /// thing telling a caller which of them to shorten — a caller who over-filled two would
    /// otherwise get two identical refusals. Same rule the property-predicate sources apply one
    /// container over.
    #[test]
    fn a_narrowing_list_above_the_cap_is_refused_and_says_which() {
        let over = vec!["x".to_string(); MAX_FILTER_VALUES + 1];
        let mut inv = match act("s", ActName::FindResourcesWith, None) {
            StageNode::Act(inv) => inv,
            other => panic!("expected an act node, got {other:?}"),
        };
        inv.resource_filter = Some(ResourceFilter {
            doc_type: over.clone(),
            tags: over,
            ..Default::default()
        });
        let c = plan_with_intention(vec![StageNode::Act(inv)], vec!["s"]);
        let errs = validate(&c).unwrap_err();
        let named: Vec<&String> = errs
            .iter()
            .filter(|e| e.reason == RefusalReason::TooManyFilterValues)
            .map(|e| &e.detail)
            .collect();
        assert_eq!(named.len(), 2, "one per over-filled list; got: {errs:?}");
        assert!(named.iter().any(|d| d.contains("resource_filter.doc_type")));
        assert!(named.iter().any(|d| d.contains("resource_filter.tags")));
    }

    /// Exactly at the cap is admitted. The bound is `>`, not `>=`.
    #[test]
    fn a_narrowing_list_exactly_at_the_cap_is_not_refused_for_its_size() {
        let mut inv = match act("s", ActName::FindResourcesWith, None) {
            StageNode::Act(inv) => inv,
            other => panic!("expected an act node, got {other:?}"),
        };
        inv.resource_filter = Some(ResourceFilter {
            doc_type: vec!["x".to_string(); MAX_FILTER_VALUES],
            ..Default::default()
        });
        let c = plan_with_intention(vec![StageNode::Act(inv)], vec!["s"]);
        let refused = validate(&c)
            .err()
            .into_iter()
            .flatten()
            .filter(|e| e.reason == RefusalReason::TooManyFilterValues)
            .count();
        assert_eq!(refused, 0, "MAX_FILTER_VALUES is at the cap, not over");
    }

    /// **A section named twice is refused, which is what bounds a closed vocabulary's list.**
    ///
    /// `[added — 2026-08-28]` Without it `with: [open_meta; 10_000]` per return validated cleanly
    /// and serialized to 9.6 MB — a plan the contract called legal that the door answers with a
    /// bare 413. Refused rather than deduplicated: a silent collapse answers a question the caller
    /// did not quite ask and says nothing about it.
    #[test]
    fn a_section_named_twice_is_refused_rather_than_collapsed() {
        let c = plan_returning(
            vec![act(
                "hits",
                ActName::FindExact,
                Some(caller_ids(IdKind::Resource)),
            )],
            vec![ReturnSpec {
                stage: StageName::parse("hits").unwrap(),
                with: vec![ResourceSection::OpenMeta, ResourceSection::OpenMeta],
            }],
        );
        let errs = validate(&c).unwrap_err();
        assert!(
            errs.iter()
                .any(|e| e.reason == RefusalReason::DuplicateSetMember),
            "got: {errs:?}"
        );
    }

    /// The same rule on the other closed vocabulary carried as a list.
    #[test]
    fn an_edge_kind_named_twice_is_refused() {
        let mut inv = match act("s", ActName::FollowFrom, Some(caller_ids(IdKind::Resource))) {
            StageNode::Act(inv) => inv,
            other => panic!("expected an act node, got {other:?}"),
        };
        inv.edge_filter = Some(EdgeFilter {
            edge_kinds: vec![EdgeKind::LeadsTo, EdgeKind::LeadsTo],
            ..Default::default()
        });
        let c = plan_with_intention(vec![StageNode::Act(inv)], vec!["s"]);
        let errs = validate(&c).unwrap_err();
        assert!(
            errs.iter()
                .any(|e| e.reason == RefusalReason::DuplicateSetMember),
            "got: {errs:?}"
        );
    }

    /// One section, once, is legal — the arm that stops the two tests above passing against a check
    /// that refuses `with` outright.
    #[test]
    fn a_section_named_once_is_admitted() {
        let c = plan_returning(
            vec![act(
                "hits",
                ActName::FindExact,
                Some(caller_ids(IdKind::Resource)),
            )],
            vec![ReturnSpec {
                stage: StageName::parse("hits").unwrap(),
                with: vec![ResourceSection::OpenMeta],
            }],
        );
        assert!(validate(&c).is_ok(), "got: {:?}", validate(&c).err());
    }

    /// **The aggregate embed bound, and it is NOT in the published family above.**
    ///
    /// `[added — 2026-08-28]` The other three ceilings are contract facts and are refused in the
    /// shape pass because they are published on the field they bound. This one is a fact about what
    /// a deployment can embed inside one wall-clock budget, so it is capability — a client raising
    /// it against a server with more memory would refuse a plan that server answers, which is the
    /// one thing the shape pass may never do. There is therefore no
    /// `the_published_..._is_the_enforced_one` sibling for it, and its absence is the point.
    #[test]
    fn a_composition_above_the_embed_budget_is_refused() {
        // Sixteen questions at the per-stage ceiling is exactly the budget; seventeen is over.
        let per_stage = MAX_INTENTION_QUERY_BYTES;
        let over = intention_budget_bytes() / per_stage + 1;
        let stages: Vec<StageNode> = (0..over)
            .map(|i| {
                act_asking(
                    &format!("s{i}"),
                    ActName::FindAboutAnywhere,
                    // DISTINCT per stage. `[fixed — 2026-08-28]` These were identical, and the
                    // fixture stopped being over the budget the moment the count started
                    // deduplicating by text — which is the correct bound and was the whole point
                    // of that change. The test had been passing for a reason that was itself the
                    // defect.
                    &format!("{i:04}{}", "x".repeat(per_stage - 4)),
                )
            })
            .collect();
        let c = plan_with_intention(stages, vec!["s0"]);
        let errs = validate(&c).unwrap_err();
        assert!(
            errs.iter().any(|e| e.reason == RefusalReason::IntentionBudgetExceeded
                && e.stage.is_none()),
            "composition-level, like the stage cap — the excess belongs to no one stage; got: {errs:?}"
        );
        // Each stage is individually legal. Without this the test would pass on the per-stage cap.
        assert!(
            !errs
                .iter()
                .any(|e| e.reason == RefusalReason::IntentionTooLong),
            "every stage is AT the per-stage ceiling, not over it; got: {errs:?}"
        );
    }

    /// **The budget counts what the SERVER EMBEDS, which is neither "every intention" nor "every
    /// stage".** Two shapes that cost nothing and were refused before this was single-sourced.
    ///
    /// `[added — 2026-08-28, found in review]` The count summed every un-embedded intention. But
    /// `texts_to_embed` keys on DISTINCT text — the shipped graph surface emits one survey stage
    /// per anchor, up to 24, all sharing one question, and its own comment says so — and it drops
    /// acts that do not search by vector, of which `find-exact` is one that shape REQUIRES to carry
    /// a question. So a plan asking the server to embed one question, or none at all, could be
    /// refused for asking too much.
    #[test]
    fn the_budget_charges_for_the_embed_set_and_not_for_every_intention() {
        let per_stage = MAX_INTENTION_QUERY_BYTES;
        let over = intention_budget_bytes() / per_stage + 1;

        // One question, many stages — the fan-out shape. Costs ONE embedding.
        let shared: Vec<StageNode> = (0..over)
            .map(|i| {
                act_asking(
                    &format!("s{i}"),
                    ActName::FindAboutAnywhere,
                    &"x".repeat(per_stage),
                )
            })
            .collect();
        assert!(
            validate(&plan_with_intention(shared, vec!["s0"])).is_ok(),
            "one question asked by many stages is one embedding, not many"
        );

        // `find-exact` carries a question because shape requires it, and that text becomes the
        // fragment's `p_query` — it is never embedded at all.
        let exact: Vec<StageNode> = (0..over)
            .map(|i| {
                act_asking(
                    &format!("s{i}"),
                    ActName::FindExact,
                    &format!("{i:04}{}", "x".repeat(per_stage - 4)),
                )
            })
            .collect();
        let charged = validate(&plan_with_intention(exact, vec!["s0"]))
            .err()
            .into_iter()
            .flatten()
            .filter(|e| e.reason == RefusalReason::IntentionBudgetExceeded)
            .count();
        assert_eq!(
            charged, 0,
            "find-exact does not search by vector, so its question reaches no embedder"
        );
    }

    /// **A caller who sent their own vectors is not charged for them.**
    ///
    /// The bound is on what the SERVER must embed, so the same question text with an embedding
    /// beside it costs nothing and must not be refused. Without this, precomputing — the one thing
    /// a caller can do to make a large plan cheap — would be the thing that made it illegal.
    #[test]
    fn precomputed_vectors_are_not_charged_against_the_embed_budget() {
        let per_stage = MAX_INTENTION_QUERY_BYTES;
        let over = intention_budget_bytes() / per_stage + 1;
        let stages: Vec<StageNode> = (0..over)
            .map(|i| {
                let node = act_asking(
                    &format!("s{i}"),
                    ActName::FindAboutAnywhere,
                    &format!("{i:04}{}", "x".repeat(per_stage - 4)),
                );
                match node {
                    StageNode::Act(mut inv) => {
                        inv.intention
                            .as_mut()
                            .expect("act_asking sets one")
                            .embedding = Some(vec![0.1; MAX_EMBEDDING_DIM]);
                        StageNode::Act(inv)
                    }
                    other => other,
                }
            })
            .collect();
        let c = plan_with_intention(stages, vec!["s0"]);
        let charged = validate(&c)
            .err()
            .into_iter()
            .flatten()
            .filter(|e| e.reason == RefusalReason::IntentionBudgetExceeded)
            .count();
        assert_eq!(
            charged, 0,
            "a vector the caller supplied is work the server does not do"
        );
    }

    /// **The seal never refuses what the gate admitted**, which is what makes `query_read::prepare`
    /// legal in running `validate` twice.
    ///
    /// `[rewritten — 2026-08-28, found in review]` The first version asserted the stronger and
    /// FALSE property that filling in `intention.embedding` cannot change any refusal, over a
    /// fixture asking one ten-byte question — so the budget check could not fire, and the test
    /// certified an invariant the same commit had broken by adding
    /// [`super::capability::validate_intention_budget`], the only read of that field in this crate.
    ///
    /// The true property is MONOTONE, not invariant: the embed only sets `embedding` to `Some`, so
    /// the counted set can only shrink. This asserts it where it bites — a composition **over** the
    /// budget without vectors and under it with them, which is exactly the divergence, plus the
    /// unchanged-refusal case beside it so the test still covers the ordinary path.
    #[test]
    fn the_gate_and_the_seal_agree_across_the_embed() {
        // The case that made the old fixture vacuous: over the budget bare, under it embedded.
        let over = intention_budget_bytes() / MAX_INTENTION_QUERY_BYTES + 1;
        let big = |embedded: bool| {
            let stages: Vec<StageNode> = (0..over)
                .map(|i| {
                    let node = act_asking(
                        &format!("s{i}"),
                        ActName::FindAboutAnywhere,
                        &format!("{i:04}{}", "x".repeat(MAX_INTENTION_QUERY_BYTES - 4)),
                    );
                    match node {
                        StageNode::Act(mut inv) if embedded => {
                            inv.intention.as_mut().expect("asking").embedding =
                                Some(vec![0.1; MAX_EMBEDDING_DIM]);
                            StageNode::Act(inv)
                        }
                        other => other,
                    }
                })
                .collect();
            plan_with_intention(stages, vec!["s0"])
        };
        assert!(
            validate(&big(false))
                .unwrap_err()
                .iter()
                .any(|e| e.reason == RefusalReason::IntentionBudgetExceeded),
            "the fixture must be over the budget BARE, or this test cannot see the field the \
             embed writes"
        );
        assert!(
            validate(&big(true)).is_ok(),
            "and under it once embedded — so the direction is gate-refuses/seal-would-pass, never \
             the reverse: {:?}",
            validate(&big(true)).err()
        );

        let bare = act_asking("s", ActName::FindAboutAnywhere, "a question");
        let embedded = match bare.clone() {
            StageNode::Act(mut inv) => {
                inv.intention.as_mut().expect("asking").embedding = Some(vec![0.1; 768]);
                StageNode::Act(inv)
            }
            other => other,
        };
        // A plan carrying a real fault, so the comparison is over a refusal LIST and not over two
        // empty ones — which is the case that would pass while proving nothing. It carries an
        // admitted ask too, validated at the gate and again at the seal through ONE session, as
        // `prepare` holds it across the embed — so the seal re-reads the ask the gate admitted.
        let shapes = loaded(vec![measurement(1)]);
        let faulty = |stage: StageNode| {
            plan_with_intention(
                vec![
                    stage,
                    act("s", ActName::FindExact, None),
                    selecting("asks", vec![asking(1, "unit")], None),
                ],
                vec!["nope"],
            )
        };
        let mut session = shapes.session();
        let before = super::validate(&faulty(bare), &mut session).unwrap_err();
        let after = super::validate(&faulty(embedded), &mut session).unwrap_err();
        assert_eq!(
            before, after,
            "the embed writes only `intention.embedding`, which no validation reads; if that stops \
             being true, `prepare`'s gate and seal can disagree and a plan can be admitted by one \
             and refused by the other"
        );
        assert!(
            before
                .iter()
                .all(|e| e.stage.as_ref().map(StageName::as_str) != Some("asks")),
            "the ask is admitted at the gate and at the seal: {before:?}"
        );
    }

    /// **A vector of the wrong shape is refused, not passed to pgvector.**
    ///
    /// `[added — 2026-08-28, found in review]` Both directions, because a cap alone would only
    /// catch one: too many floats was 4 MB of body that validated cleanly, too few reached pgvector
    /// and came back as an opaque 500. Neither told the caller anything.
    #[test]
    fn a_query_vector_of_the_wrong_dimension_is_refused_in_both_directions() {
        for len in [MAX_EMBEDDING_DIM - 1, MAX_EMBEDDING_DIM + 1] {
            let node = match act_asking("s", ActName::FindAboutAnywhere, "q") {
                StageNode::Act(mut inv) => {
                    inv.intention.as_mut().expect("asking").embedding = Some(vec![0.1; len]);
                    StageNode::Act(inv)
                }
                other => other,
            };
            let errs = validate(&plan_with_intention(vec![node], vec!["s"])).unwrap_err();
            assert!(
                errs.iter()
                    .any(|e| e.reason == RefusalReason::MalformedEmbedding),
                "{len} floats must be refused; got: {errs:?}"
            );
        }
    }

    /// **A well-shaped vector carrying impossible values is refused with the wrong-shape vector.**
    ///
    /// Right length, wrong numbers: a NaN poisons every cosine it touches (NaN distances order as
    /// "unknown" and a score computed from one is a score nobody can act on), an infinite value
    /// overflows the norm the cosine divides by, and a zero or astronomic norm is a vector for no
    /// model — the corpus's space is unit-normalized, so anything outside many orders of magnitude
    /// around 1.0 is not a question, it is a probe. All four today reach pgvector and surface as
    /// driver errors this door renders as an opaque 500.
    #[test]
    fn a_query_vector_with_non_finite_or_absurd_values_is_refused() {
        let mut nan = vec![0.0_f32; MAX_EMBEDDING_DIM];
        nan[0] = f32::NAN;
        let mut inf = vec![0.0_f32; MAX_EMBEDDING_DIM];
        inf[0] = f32::INFINITY;
        let zero = vec![0.0_f32; MAX_EMBEDDING_DIM];
        let absurd = vec![1.0e9_f32; MAX_EMBEDDING_DIM];
        for (label, vector) in [
            ("NaN", nan),
            ("infinity", inf),
            ("all-zero", zero),
            ("astronomic", absurd),
        ] {
            let node = match act_asking("s", ActName::FindAboutAnywhere, "q") {
                StageNode::Act(mut inv) => {
                    inv.intention.as_mut().expect("asking").embedding = Some(vector);
                    StageNode::Act(inv)
                }
                other => other,
            };
            let errs = validate(&plan_with_intention(vec![node], vec!["s"])).unwrap_err();
            assert!(
                errs.iter()
                    .any(|e| e.reason == RefusalReason::MalformedEmbedding),
                "a vector carrying {label} must be refused; got: {errs:?}"
            );
        }
    }

    /// **A combinator naming one stage twice is refused**, which is what bounds a list that has no
    /// `max_items` and cannot have one — the ceiling is per-op, and only the ordered ops have one.
    ///
    /// `[added — 2026-08-28, found in review]` A million repeated inputs validated cleanly at 4 MB.
    /// Inputs must name DECLARED stages, so refusing repeats bounds the field at `MAX_STAGES`.
    #[test]
    fn a_combinator_naming_one_input_twice_is_refused() {
        let c = plan_with_intention(
            vec![
                act("a", ActName::FindExact, Some(caller_ids(IdKind::Resource))),
                StageNode::Combine(CombineNode {
                    name: StageName::parse("both").unwrap(),
                    op: CombineOp::Union,
                    inputs: vec![
                        StageName::parse("a").unwrap(),
                        StageName::parse("a").unwrap(),
                    ],
                }),
            ],
            vec!["a"],
        );
        let errs = validate(&c).unwrap_err();
        assert!(
            errs.iter()
                .any(|e| e.reason == RefusalReason::DuplicateSetMember),
            "combining a set with itself yields the set; got: {errs:?}"
        );
    }

    /// **A long list of undeclared names is answered with a SHORT refusal list.**
    ///
    /// `[added — 2026-08-28, found in review]` The duplicate guard above `break`s on the first
    /// repeat, and that does not protect the dangling-reference walk below it: a repeat of an
    /// *undeclared* name trips the duplicate guard once and then falls through. So the refusal list
    /// grew with the input — 4 MB of repeated names became roughly a million refusals, built in
    /// memory, serialized whole as a 400, and built twice because `prepare` validates either side
    /// of the embed.
    ///
    /// This is the bite: against the unbroken loop the assertion below sees 20,000 refusals, not a
    /// number bounded by the plan's node count.
    #[test]
    fn a_long_list_of_undeclared_names_yields_a_bounded_refusal_list() {
        let repeats = 20_000;
        let c = plan_with_intention(
            vec![
                act("a", ActName::FindExact, Some(caller_ids(IdKind::Resource))),
                StageNode::Combine(CombineNode {
                    name: StageName::parse("both").unwrap(),
                    op: CombineOp::Union,
                    inputs: (0..repeats)
                        .map(|_| StageName::parse("nowhere").unwrap())
                        .collect(),
                }),
            ],
            vec!["a"],
        );
        let errs = validate(&c).unwrap_err();
        // A combine stage of more inputs than any legal plan has stages is refused up front as
        // `list_too_long`, before the per-input `dangling_reference` check walks them.
        assert!(
            errs.iter().any(|e| e.reason == RefusalReason::ListTooLong),
            "the over-long input list must be refused; got {} refusals",
            errs.len()
        );
        assert!(
            errs.len() <= MAX_STAGES,
            "the refusal list must be bounded by the plan's size, not by the length of one \
             unbounded field: {repeats} repeats produced {} refusals",
            errs.len()
        );
    }

    /// The cap the shape pass enforces and the count the contract publishes are one number.
    #[cfg(feature = "web-api")]
    #[test]
    fn the_published_id_set_ceiling_is_the_enforced_one() {
        use utoipa::PartialSchema;
        let schema = serde_json::to_value(IdSet::schema()).expect("IdSet has a schema");
        let published = schema
            .pointer("/properties/ids/maxItems")
            .and_then(serde_json::Value::as_u64)
            .expect("`IdSet::ids` publishes a `maxItems`");
        assert_eq!(published as usize, MAX_ID_SET_IDS);
    }

    /// A composition with no returns answers nothing — the contract's `returns: minItems 1`,
    /// enforced rather than assumed (audit finding F6: an empty `returns` compiled and ran,
    /// answering 200 where the contract says 400).
    #[test]
    fn a_composition_with_no_returns_is_refused() {
        let c = plan_with_intention(
            vec![act(
                "hits",
                ActName::FindExact,
                Some(caller_ids(IdKind::Resource)),
            )],
            vec![],
        );
        let errs = validate(&c).unwrap_err();
        let no_returns = RefusalReason::NoReturns;
        assert!(
            errs.iter()
                .any(|e| e.reason == no_returns && e.stage.is_none()),
            "composition-level, like no-stages — the omission belongs to no stage; got: {errs:?}"
        );

        // And a one-return composition does not get it — the refusal is about the empty list, not
        // about returns generally.
        let ok = plan_with_intention(
            vec![act(
                "hits",
                ActName::FindExact,
                Some(caller_ids(IdKind::Resource)),
            )],
            vec!["hits"],
        );
        assert!(validate(&ok).is_ok(), "got: {:?}", validate(&ok).err());
    }

    #[test]
    fn survey_declines_limit_because_its_bound_is_a_funnel_width() {
        // `survey` admits `regions` and not `limit`, because `wayfind_region_scores` takes a funnel
        // width and has no rows to limit. A term is never reinterpreted to fit.
        //
        // `[amended — 2026-08-16]` This used to also earn `NotSeparablyReachable` because survey
        // was absent from `CALLABLE_FRAGMENTS`. Survey is now reachable, so the only refusals are
        // `BoundTermNotApplicable` (limit) and `MissingIntention` (no query on the stage). The
        // assertion checks the limit refusal is among them.
        let mut node = act("shape", ActName::Survey, Some(caller_ids(IdKind::Cogmap)));
        if let StageNode::Act(a) = &mut node {
            a.terms.insert(BoundTerm::Limit, 10);
        }
        let errs = validate(&plan(vec![node], vec!["shape"])).unwrap_err();
        assert!(errs
            .iter()
            .any(|e| e.reason == RefusalReason::BoundTermNotApplicable));
    }

    /// **A bound term an act does not admit is refused before execution.** The admission arm of
    /// `BoundTermNotApplicable` — `!decl.accepts_bound_terms.contains(term)` in `capability.rs` —
    /// had no witness anywhere in the tree. The negative-value arm was witnessed
    /// ([`a_negative_paging_term_is_refused_rather_than_handed_to_postgres`]) and the declaration
    /// arm was witnessed by [`survey_declines_limit_because_its_bound_is_a_funnel_width`], but
    /// nothing would go red if `survey` or `find-resources-with` silently gained `Offset`.
    ///
    /// `[added — 2026-08-18]` PR #708 ADDED a term to an act, which makes the blast radius of
    /// "which acts admit which terms" exactly the thing that is unguarded. `find-resources-with`
    /// declares `accepts_bound_terms: vec![]` while being row-returning — the shape most likely to
    /// acquire one by mistake — and `survey` admits `Regions` and not `Offset`. Both must refuse
    /// `Offset` statically, before execution.
    ///
    /// Parameterised over both acts so the test fails if the admission check is removed for
    /// EITHER an act that admits no terms at all or one that admits a different term.
    #[test]
    fn an_offset_on_an_act_that_does_not_admit_it_is_refused_before_execution() {
        for a in [ActName::FindResourcesWith, ActName::Survey] {
            let mut node = act("s", a.clone(), None);
            if let StageNode::Act(inv) = &mut node {
                inv.terms.insert(BoundTerm::Offset, 10);
            }
            let c = plan_with_intention(vec![node], vec!["s"]);
            let errs = validate(&c).unwrap_err();
            assert!(
                errs.iter()
                    .any(|e| e.reason == RefusalReason::BoundTermNotApplicable),
                "{a:?} does not admit `offset` and must refuse it statically, before execution; \
                 got: {errs:?}"
            );
        }
    }

    /// **Every narrowing this door drops is refused — all nine, not the one that had a test.**
    ///
    /// A narrowing is "declined, never ignored": accepting one the compiler emits no slot for
    /// answers a different question than the one asked, and then echoes the filter back in
    /// `narrowed_by` as evidence for the answer.
    ///
    /// Written as one parameterised case per field because the rule is about the SET. Eight of the
    /// nine arms had no witness while `tags` had one, so restricting the rule to `tags` — or
    /// dropping any single arm — survived the whole suite. A test per field would have the same
    /// hole the moment a tenth narrowing is added; this one at least fails loudly when an existing
    /// arm goes missing.
    ///
    /// Presence, not exclusivity: `stage` / `status` / `doc_type` also carry closed vocabularies, so
    /// a case may legitimately raise `UnknownFilterValue` beside the refusal under test.
    /// `[stale — 2026-08-15]` That variant is DELETED and nothing raises it; the "closed
    /// vocabularies" half was already false per ADJ-10. The reason this helper still filters by
    /// discriminant is unchanged — a plan can raise more than one refusal at once — but the example
    /// it gives no longer exists. The
    /// validator returns ALL refusals, so asserting the one this test is about stays sharp.
    #[test]
    fn every_narrowing_this_door_cannot_apply_is_refused_and_none_is_silently_dropped() {
        /// One case: a label, the narrowing the caller supplied, and the fragment of the refusal
        /// that must name it back.
        type NarrowingCase = (&'static str, Box<dyn Fn(&mut ActInvocation)>, &'static str);

        let cases: Vec<NarrowingCase> = vec![
            (
                "tags",
                Box::new(|a: &mut ActInvocation| {
                    a.resource_filter = Some(ResourceFilter {
                        tags: vec!["x".to_string()],
                        ..Default::default()
                    })
                }),
                "narrow by `tags`",
            ),
            (
                "facets",
                Box::new(|a: &mut ActInvocation| {
                    a.resource_filter = Some(ResourceFilter {
                        facets: vec![FacetPredicate {
                            key: "k".to_string(),
                            value: "v".to_string(),
                        }],
                        ..Default::default()
                    })
                }),
                "narrow by `facets`",
            ),
            (
                "stage",
                Box::new(|a: &mut ActInvocation| {
                    a.resource_filter = Some(ResourceFilter {
                        stage: Some("done".to_string()),
                        ..Default::default()
                    })
                }),
                "narrow by `stage`",
            ),
            (
                "status",
                Box::new(|a: &mut ActInvocation| {
                    a.resource_filter = Some(ResourceFilter {
                        status: Some("active".to_string()),
                        ..Default::default()
                    })
                }),
                "narrow by `status`",
            ),
            (
                "owner",
                Box::new(|a: &mut ActInvocation| {
                    a.resource_filter = Some(ResourceFilter {
                        owner: Some("@someone".to_string()),
                        ..Default::default()
                    })
                }),
                "narrow by `owner`",
            ),
            (
                "title_contains",
                Box::new(|a: &mut ActInvocation| {
                    a.resource_filter = Some(ResourceFilter {
                        title_contains: Some("pipe".to_string()),
                        ..Default::default()
                    })
                }),
                "narrow by `title_contains`",
            ),
            (
                "created",
                Box::new(|a: &mut ActInvocation| {
                    a.resource_filter = Some(ResourceFilter {
                        created: Some(TimeRange {
                            from: Some(chrono::Utc::now()),
                            until: None,
                        }),
                        ..Default::default()
                    })
                }),
                "narrow by `created`",
            ),
            (
                "updated",
                Box::new(|a: &mut ActInvocation| {
                    a.resource_filter = Some(ResourceFilter {
                        updated: Some(TimeRange {
                            from: None,
                            until: Some(chrono::Utc::now()),
                        }),
                        ..Default::default()
                    })
                }),
                "narrow by `updated`",
            ),
            (
                // `[changed — 2026-08-14]` Was "two doc types", expecting *"holds exactly one
                // value"* — a refusal about the FRAGMENT's single `text` slot, which admitted one
                // value and refused several. `doc_type` is no longer a modifier at all, so the case
                // is now ONE value and the refusal is about the field rather than its arity. Kept as
                // a changed case rather than a new one beside a deleted one, so the diff shows a
                // refusal that widened and not a witness that vanished.
                "doc_type",
                Box::new(|a: &mut ActInvocation| {
                    a.resource_filter = Some(ResourceFilter {
                        doc_type: vec!["task".to_string()],
                        ..Default::default()
                    })
                }),
                "narrow by `doc_type`",
            ),
            (
                "a property predicate",
                Box::new(|a: &mut ActInvocation| {
                    a.properties = vec![PropertyPredicate {
                        key: "k".to_string(),
                        op: PropertyOp::HasKey,
                    }]
                }),
                "belongs in a filter container",
            ),
            (
                // `[changed — 2026-08-14]` The refusal moved. It came from an UNCONDITIONAL site
                // ("this door does not yet apply edge filters"), which is retired now that
                // `follow-from` compiles to a fragment carrying both of `EdgeFilter`'s axes. What
                // refuses here is the PER-ACT check, which was dead code while the unconditional
                // one ran first — so this case now witnesses a different, narrower rule: a find act
                // does not traverse an edge, so it cannot filter one.
                "an edge filter",
                Box::new(|a: &mut ActInvocation| {
                    a.edge_filter = Some(EdgeFilter {
                        properties: vec![],
                        edge_kinds: vec![EdgeKind::LeadsTo],
                        labels: vec![],
                    })
                }),
                "cannot apply edge filters",
            ),
        ];

        // The denominator, stated so a shrinking case list is a failure rather than a quieter test.
        assert_eq!(cases.len(), 11, "eleven narrowings a find act drops");

        for (label, supply, expected) in cases {
            let mut node = act("hits", ActName::FindExact, None);
            if let StageNode::Act(a) = &mut node {
                supply(a);
            }
            let errs = validate(&plan(vec![node], vec!["hits"]))
                .expect_err("an unapplied narrowing must refuse");
            assert!(
                errs.iter()
                    .any(|e| e.reason == RefusalReason::FilterNotApplicable
                        && e.detail.contains(expected)),
                "supplying {label} must be DECLINED, naming what it declined; got: {errs:?}"
            );
        }
    }

    /// The other half of the rule above: **the seven that moved are ADMITTED on the act they moved
    /// to.**
    ///
    /// `[added — 2026-08-14]` Without this, the amendment that stopped `doc_type` from being a
    /// modifier reads as a refusal getting stricter, and a later reader could satisfy the test above
    /// by refusing the resource filter EVERYWHERE — including on the one act whose parameter it now
    /// is. That would pass the whole suite and delete the feature.
    ///
    /// A refusal that stops firing has to be shown to have stopped for the right reason, and the
    /// right reason here is that the narrowing has a home rather than that it was dropped.
    #[test]
    fn the_narrowings_a_find_act_refuses_are_admitted_on_find_resources_with() {
        let mut node = act("sel", ActName::FindResourcesWith, None);
        if let StageNode::Act(a) = &mut node {
            // Every field at once, including a MULTI-VALUE doc_type — the case the find fragments
            // called inexpressible, and the capability this act was built to add.
            a.resource_filter = Some(ResourceFilter {
                doc_type: vec!["task".to_string(), "session".to_string()],
                tags: vec!["ci".to_string()],
                facets: vec![FacetPredicate {
                    key: "domain".to_string(),
                    value: "search".to_string(),
                }],
                stage: Some("in-progress".to_string()),
                status: Some("active".to_string()),
                owner: Some("@someone".to_string()),
                title_contains: Some("door".to_string()),
                // The open-key slot, in the same "every field at once" case: it is a narrowing this
                // act admits, not a special one bolted beside them.
                properties: vec![PropertyPredicate {
                    key: "derived_from".to_string(),
                    op: PropertyOp::Contains {
                        values: vec![serde_json::json!("spec-a")],
                    },
                }],
                // Both time ranges, one with both ends and one open above.
                created: Some(TimeRange {
                    from: Some(at("2026-01-01T00:00:00Z")),
                    until: Some(at("2026-07-01T00:00:00Z")),
                }),
                updated: Some(TimeRange {
                    from: Some(at("2026-06-01T00:00:00Z")),
                    until: None,
                }),
                unrecognized: Default::default(),
            });
        }
        // Returned nowhere: a selection orders nothing, so asking for its rows is
        // `StageNotReturnable`. This plan is about what the FILTER does, so it returns no stage —
        // which `NoReturns` would refuse, so the selection is piped into a find act that IS
        // returnable, which is also the shape a caller would really write.
        let mut sink = act("hits", ActName::FindExact, None);
        if let StageNode::Act(a) = &mut sink {
            a.inputs = vec![StageInput::Upstream {
                relation: StageRelation::Bound,
                stage: StageName::parse("sel").unwrap(),
            }];
        }
        let result = validate(&plan(vec![node, sink], vec!["hits"]));
        assert!(
            result.is_ok(),
            "every resource narrowing is a parameter of `find-resources-with`, and a plan \
             selecting with one and piping it into a find act is legal; got: {result:?}"
        );
    }

    /// **The one filter field whose LENGTH is a cost multiplier is capped.**
    ///
    /// `[added — 2026-08-14]` Each facet predicate is evaluated against every candidate row, so cost
    /// is `|visible set| × |facets|` and an authenticated caller picks the second factor. Refused
    /// rather than clamped: clamping answers a different question silently, which is the whole thing
    /// this act exists to stop.
    ///
    /// The boundary is asserted on both sides, so a cap that drifted to "any facets at all" or to
    /// "no cap" both fail here rather than one of them passing quietly.
    #[test]
    fn a_selection_caps_the_facet_predicates_that_multiply_per_row_cost() {
        let facets = |n: usize| {
            (0..n)
                .map(|i| FacetPredicate {
                    key: format!("k{i}"),
                    value: "v".to_string(),
                })
                .collect::<Vec<_>>()
        };
        let plan_with = |n: usize| {
            let mut node = act("sel", ActName::FindResourcesWith, None);
            if let StageNode::Act(a) = &mut node {
                a.resource_filter = Some(ResourceFilter {
                    facets: facets(n),
                    ..Default::default()
                });
            }
            let mut sink = act("hits", ActName::FindExact, None);
            if let StageNode::Act(a) = &mut sink {
                a.inputs = vec![StageInput::Upstream {
                    relation: StageRelation::Bound,
                    stage: StageName::parse("sel").unwrap(),
                }];
            }
            plan(vec![node, sink], vec!["hits"])
        };

        assert!(
            validate(&plan_with(32)).is_ok(),
            "the cap itself must be admitted, or the boundary is off by one"
        );
        let errs = validate(&plan_with(33)).expect_err("one past the cap must refuse");
        assert!(
            errs.iter()
                .any(|e| e.reason == RefusalReason::FilterNotApplicable
                    && e.detail.contains("per-row predicates")
                    && e.detail.contains("33 facet")),
            "the refusal must name what it declined and why — and since 2026-08-15 it must break \
             the count down by field, because the cap now counts two of them together; got: {errs:?}"
        );
    }

    #[test]
    fn an_edge_filter_on_a_resource_only_act_is_declined_not_ignored() {
        let mut node = act("hits", ActName::FindExact, None);
        if let StageNode::Act(a) = &mut node {
            a.edge_filter = Some(EdgeFilter {
                properties: vec![],
                edge_kinds: vec![EdgeKind::LeadsTo],
                labels: vec![],
            });
        }
        let errs = validate(&plan(vec![node], vec!["hits"])).unwrap_err();
        assert!(errs
            .iter()
            .any(|e| e.reason == RefusalReason::FilterNotApplicable));
    }

    #[test]
    fn a_find_about_stage_without_a_threaded_intention_refuses_rather_than_substituting() {
        // "I chose not to embed" and "I cannot embed" stay distinguishable.
        //
        // `[strengthened at beat D — 2026-08-08]` This used to pin the MissingIntention refusal
        // SPECIFICALLY — present without an intention, gone with one — rather than full legality,
        // because `find-about-anywhere` was ALSO `NotSeparablyReachable` and so could never be
        // legal whatever the intention said. With `search_wide` mapped to `query_find_wide` that
        // second refusal is gone, and the assertion can be what it always wanted to be: an
        // intention makes this plan VALID, not merely less refused. Asserting `is_ok()` is strictly
        // stronger than asserting one reason's absence, which would also hold if the plan were
        // refused for three other reasons.
        let mut c = plan(
            vec![act("wide", ActName::FindAboutAnywhere, None)],
            vec!["wide"],
        );
        clear_intentions(&mut c);
        let errs = validate(&c).unwrap_err();
        assert!(errs
            .iter()
            .any(|e| e.reason == RefusalReason::MissingIntention));

        set_intentions(&mut c, "salience");
        assert!(
            validate(&c).is_ok(),
            "with an intention threaded and its mechanic reachable, the plan is legal; got: {:?}",
            validate(&c).err()
        );
    }

    #[test]
    fn an_unbuilt_act_is_refused_as_not_implemented() {
        // `admit` is the one declared-and-unbuilt act — the anti-act. A plan naming it is refused
        // statically, never attempted, and as `NotImplemented` rather than reachability.
        let errs =
            validate(&plan(vec![act("cold", ActName::Admit, None)], vec!["cold"])).unwrap_err();
        assert!(errs
            .iter()
            .any(|e| e.reason == RefusalReason::NotImplemented));
    }

    #[test]
    fn a_region_set_without_provenance_is_refused() {
        // Context regions and cogmap regions are both RegionId and are NOT interchangeable — a
        // context region's id 404s at the sole consumer of region ids. Checked here, that is a
        // declined plan; unchecked, it is a rediscovered 404.
        //
        // The act is incidental — the check reads the id SET — and moving it to a find act would
        // trade one companion refusal for another, since no act accepts a region bound either.
        let c = plan(
            vec![act(
                "r",
                ActName::FollowFrom,
                Some(caller_ids_no_provenance(IdKind::Region)),
            )],
            vec!["r"],
        );
        let errs = validate(&c).unwrap_err();
        assert!(errs
            .iter()
            .any(|e| e.reason == RefusalReason::MissingProvenance));
    }

    #[test]
    fn a_kind_changing_hop_is_expressible_so_the_region_phase_is_not_foreclosed() {
        // Spec §4 requirement 3. No v1 act changes kind, so without this a resource-shaped
        // assumption could pass everything and quietly make region-mediated composition
        // unbuildable. `cogmap in -> region out` is a legal SHAPE today with no SQL change.
        //
        // `[re-pointed — 2026-08-12]` This asserted `validate(&c).is_ok()`, and that stopped being
        // true when `survey` left `CALLABLE_FRAGMENTS`: the only act that produces regions is now
        // unreachable from this surface, so **no plan `validate` accepts changes kind at all**, and
        // there is no reachable act to move this example onto. That is a fact about the flip, and
        // this is where it is recorded rather than absorbed.
        //
        // `[re-pointed again — 2026-08-16]` Survey is now REACHABLE and produces RESOURCES, not
        // regions (the ratified ⟨3⟩ redesign). So `cogmap in -> resource out` is both expressible
        // AND capability-reachable: `validate` accepts it. The "kind-changing hop" framing no
        // longer applies — survey takes a cogmap bound and produces resources, which is a
        // kind-changing hop (cogmap→resource) that is now fully reachable. The test asserts both
        // passes are clean.
        let c = plan(
            vec![act(
                "shape",
                ActName::Survey,
                Some(caller_ids(IdKind::Cogmap)),
            )],
            vec!["shape"],
        );

        let shape = validate_shape(&c);
        assert!(
            shape.is_empty(),
            "a kind-changing hop must stay EXPRESSIBLE; the shape pass refused it: {shape:?}"
        );

        // `[re-pointed again — 2026-08-16]` Survey is now REACHABLE and produces RESOURCES, not
        // regions (the ratified ⟨3⟩ redesign). `act()` now supplies a natural intention for survey
        // (via `natural_intention`), so `validate` accepts this plan — it is a valid cogmap→resource
        // hop. The "kind-changing hop" framing no longer applies as a refusal; it is now a valid
        // composition.
        validate(&c).expect("survey with an intention validates clean — it is reachable now");
    }

    // ---- Task 7b: the property predicate ----------------------------------------------------

    #[test]
    fn a_stale_subject_tagged_predicate_still_reaches_a_named_refusal() {
        // **The tombstone, end to end.** `PropertySubject` is deleted, so `content_block` — which
        // spec §12 refused as `UnknownFilterValue` because a block is addressable and not
        // queryable — no longer has an enum arm to be unknown in. What must NOT happen is that the
        // stale body becomes unparseable: `ActInvocation` carries `deny_unknown_fields`, so if the
        // field itself had been removed this plan would die in serde with a 400 outside
        // `ErrorBody`, and the caller would be told their request is malformed rather than where
        // their predicate now belongs.
        let wire = serde_json::json!({
            "stages": [{
                "name": "s",
                "act": "find-exact",
                "intention": { "query": "anything" },
                "properties": [{
                    "subject": "content_block",
                    "key": "block_role",
                    "op": { "op": "has_key" }
                }]
            }],
            "outcome": { "returns": [{ "stage": "s" }] }
        });
        let c: Composition =
            serde_json::from_value(wire).expect("a stale subject tag must still parse");
        let errs = validate(&c).unwrap_err();
        let redirect = errs
            .iter()
            .find(|e| e.reason == RefusalReason::FilterNotApplicable)
            .expect("the tombstone must refuse, and by name");
        // The refusal has to say where the capability went. It can no longer say WHICH container —
        // the tag that would have told it apart is gone — so it must name both.
        assert!(
            redirect.detail.contains("resource_filter.properties")
                && redirect.detail.contains("edge_filter.properties"),
            "a refusal that does not say where the capability went is a dead end; got {}",
            redirect.detail
        );
        // The refusal it replaced (`UnknownFilterValue`) is gone from the enum entirely, not merely
        // unreachable — deleting the variant is what makes that a compile-time fact rather than a
        // thing this assertion would have to keep checking.
    }

    #[test]
    fn an_empty_property_key_is_refused_rather_than_matching_everything() {
        let c = plan_with_property("", PropertyOp::HasKey);
        assert!(validate(&c).is_err());
    }

    #[test]
    fn contains_with_no_values_is_refused_because_it_narrows_nothing() {
        // An empty list is not "match all" and is not "match none" — it is a caller mistake, and
        // silently treating it as either is the confident-empty failure this contract exists to end.
        let c = plan_with_property("tags", PropertyOp::Contains { values: vec![] });
        assert!(validate(&c).is_err());
    }

    /// A JSON string value that serializes to exactly `bytes` bytes (its two quotes included).
    fn value_of_bytes(bytes: usize) -> serde_json::Value {
        let v = serde_json::json!("x".repeat(bytes - 2));
        assert_eq!(property_value_bytes(&v), bytes);
        v
    }

    /// One `list-resources-with` stage over a context, carrying `resource_filter` exactly as given,
    /// parsed from the wire the way every door reads a plan.
    fn wire_selection(resource_filter: serde_json::Value) -> Composition {
        serde_json::from_value(serde_json::json!({
            "stages": [{
                "name": "work",
                "act": "list-resources-with",
                "inputs": [{"from": "caller", "as": "bound",
                            "ids": {"kind": "context",
                                    "ids": ["019fbb77-72a3-72e1-bbbd-13eb6aa64982"]}}],
                "resource_filter": resource_filter,
            }],
            "outcome": {"returns": [{"stage": "work"}]},
        }))
        .unwrap_or_else(|e| panic!("the plan parses: {e}"))
    }

    /// **A `resource_filter` field this server does not declare is refused by name, never
    /// ignored.** `created_at` for `created` used to parse and narrow nothing, so the stage answered
    /// every resource in the bound and said nothing of why.
    ///
    /// FAILS IF: `ResourceFilter` stops capturing unknown keys (the plan validates), or the check
    /// moves into the shape pass (`validate_shape` raises it, and a stale `--check` would refuse a
    /// field a newer server declares).
    #[test]
    fn an_unknown_resource_filter_field_is_refused_naming_it() {
        let typo = wire_selection(serde_json::json!({
            "created_at": {"from": "2026-11-01T00:00:00Z"},
        }));
        let errs = validate(&typo).expect_err("an unknown field must not narrow nothing");
        let hit: Vec<_> = errs
            .iter()
            .filter(|e| e.reason == RefusalReason::UnknownFilterField)
            .collect();
        assert_eq!(hit.len(), 1, "one refusal: {errs:?}");
        assert_eq!(
            errs.len(),
            1,
            "and nothing else is wrong with the plan: {errs:?}"
        );
        assert_eq!(hit[0].stage.as_ref().map(|s| s.as_str()), Some("work"));
        assert!(
            hit[0]
                .detail
                .starts_with("`resource_filter` has no field named \"created_at\";"),
            "the detail names the field: {}",
            hit[0].detail
        );
        assert!(
            hit[0].detail.contains("`created`") && hit[0].detail.contains("`updated`"),
            "the detail lists the declared fields, so the caller can find the one they meant: {}",
            hit[0].detail
        );
        assert!(
            super::validate_shape(&typo)
                .iter()
                .all(|e| e.reason != RefusalReason::UnknownFilterField),
            "the field set is this server's: the shape pass, which clients run, must not raise it"
        );

        // Control: the field spelled as declared validates, so the refusal is about the name.
        let spelled = wire_selection(serde_json::json!({
            "created": {"from": "2026-11-01T00:00:00Z"},
        }));
        assert!(validate(&spelled).is_ok(), "{:?}", validate(&spelled).err());

        // On an act that admits no resource filter the unknown key is still named, beside the
        // redirect for the declared field it also carries.
        let mut on_find: serde_json::Value = serde_json::to_value(&typo).expect("serializes");
        on_find["stages"][0]["resource_filter"] =
            serde_json::json!({"update": {}, "doc_type": ["task"]});
        on_find["stages"][0]["act"] = serde_json::json!("follow-from");
        let on_find: Composition = serde_json::from_value(on_find).expect("parses");
        let errs = validate(&on_find).expect_err("must refuse");
        assert!(
            errs.iter()
                .any(|e| e.reason == RefusalReason::UnknownFilterField
                    && e.detail.contains("\"update\"")),
            "{errs:?}"
        );
    }

    /// Many unknown keys are ONE refusal naming the first eight, each cut to 64 bytes and
    /// JSON-escaped, so a body of keys never becomes a larger refusal list or echoes a payload.
    #[test]
    fn many_unknown_resource_filter_fields_are_one_bounded_refusal() {
        let mut filter = serde_json::Map::new();
        for i in 0..20 {
            filter.insert(format!("k{i:02}"), serde_json::json!(1));
        }
        let long = format!("{}`\n", "z".repeat(200));
        filter.insert(long, serde_json::json!(1));
        let c = wire_selection(serde_json::Value::Object(filter));
        let errs = validate(&c).expect_err("must refuse");
        let hit: Vec<_> = errs
            .iter()
            .filter(|e| e.reason == RefusalReason::UnknownFilterField)
            .collect();
        assert_eq!(hit.len(), 1, "{errs:?}");
        let d = &hit[0].detail;
        assert!(d.contains("\"k00\"") && d.contains("\"k07\""), "{d}");
        assert!(!d.contains("\"k08\""), "only eight are named: {d}");
        assert!(d.contains(" and 13 more;"), "the rest are counted: {d}");
        assert!(!d.contains(&"z".repeat(65)), "a long key is cut: {d}");

        // The long key alone, to see the cut and the escaping.
        let mut alone = serde_json::Map::new();
        alone.insert(format!("{}`\n", "z".repeat(200)), serde_json::json!(1));
        let errs = validate(&wire_selection(serde_json::Value::Object(alone))).expect_err("refuse");
        let d = &errs[0].detail;
        assert!(d.contains("(cut to 64 bytes)"), "{d}");
        assert!(
            !d.contains('\n'),
            "no raw control character reaches the detail: {d}"
        );
    }

    /// **The unknown key survives a parse and a re-serialization**, which is the CLI door: it reads
    /// the plan into a `Composition` and sends that. Dropped here, a typo would vanish before the
    /// server could refuse it, and the stage would answer unnarrowed.
    #[test]
    fn an_unknown_resource_filter_field_survives_a_round_trip() {
        let typo = wire_selection(serde_json::json!({"created_at": {"from": "x"}, "tags": ["a"]}));
        let sent = serde_json::to_value(&typo).expect("serializes");
        assert_eq!(
            sent["stages"][0]["resource_filter"],
            serde_json::json!({"tags": ["a"], "created_at": {"from": "x"}}),
            "the CLI relays exactly what its caller wrote"
        );
        let reread: Composition = serde_json::from_value(sent).expect("re-parses");
        assert_eq!(reread, typo);
    }

    /// One returned `follow-from` stage seeded by one resource, carrying `edge_filter` as given,
    /// parsed from the wire the way every door reads a plan.
    fn wire_walk(edge_filter: serde_json::Value) -> Composition {
        serde_json::from_value(serde_json::json!({
            "stages": [{
                "name": "walk",
                "act": "follow-from",
                "inputs": [{"from": "caller", "as": "seed",
                            "ids": {"kind": "resource",
                                    "ids": ["019fbb77-72a3-72e1-bbbd-13eb6aa64982"]}}],
                "edge_filter": edge_filter,
            }],
            "outcome": {"returns": [{"stage": "walk"}]},
        }))
        .unwrap_or_else(|e| panic!("the plan parses: {e}"))
    }

    /// **An edge predicate on an edge column is refused by name, never answered.** `created`,
    /// `edge_kind`, `label`, `polarity` and `weight` are columns of `kb_edges`, never edge property
    /// rows, so a predicate on one matched nothing and the walk answered empty: a caller asking
    /// "edges created after X" was told "none" for a question never asked. Every operator, in both
    /// the full pass and `validate_shape`, which is what `temper query --check` runs.
    ///
    /// FAILS IF: `EDGE_COLUMN_FIELDS` loses a field, or the column check stops reading
    /// `edge_filter.properties` (the plan validates and the walk answers empty).
    #[test]
    fn an_edge_predicate_on_an_edge_column_is_refused_naming_the_field() {
        let ops = [
            serde_json::json!({"op": "compare", "direction": "gte",
                               "value": "2026-07-01T00:00:00Z"}),
            serde_json::json!({"op": "has_key"}),
            serde_json::json!({"op": "contains", "values": ["x"]}),
        ];
        let lives = [
            ("created", "No filter narrows an edge by it"),
            ("edge_kind", "Narrow by it with `edge_filter.edge_kinds`"),
            ("label", "Narrow by it with `edge_filter.labels`"),
            ("polarity", "No filter narrows an edge by it"),
            ("weight", "No filter narrows an edge by it"),
        ];
        for (field, reached) in lives {
            for op in &ops {
                let c = wire_walk(serde_json::json!({
                    "properties": [{"key": "since", "op": {"op": "has_key"}},
                                   {"key": field, "op": op}],
                }));
                for (pass, errs) in [
                    ("validate", validate(&c).expect_err("must refuse")),
                    ("validate_shape", super::validate_shape(&c)),
                ] {
                    let hit: Vec<_> = errs
                        .iter()
                        .filter(|e| e.reason == RefusalReason::ColumnNotAProperty)
                        .collect();
                    assert_eq!(hit.len(), 1, "{pass}, `{field}` {op}: got {errs:?}");
                    assert_eq!(errs.len(), 1, "{pass}: nothing else is wrong: {errs:?}");
                    let d = &hit[0].detail;
                    assert!(
                        d.starts_with(&format!("`{field}` is read as a property here, but it is"))
                            && d.contains("a column of every edge")
                            && d.contains(reached),
                        "{pass}: the detail names the field and where it lives: {d}"
                    );
                    assert!(
                        d.ends_with(
                            "1 in `edge_filter.properties` name it, the first \
                             `edge_filter.properties[1]`"
                        ),
                        "{pass}: the detail names the container and the position: {d}"
                    );
                }
            }
        }

        // Control: an edge property key that is no column validates, so the refusal is the field.
        // `created_at` and `temper-created` are plain keys on an edge, which has no frontmatter.
        for key in ["since", "created_at", "temper-created", "source_id"] {
            let c = wire_walk(serde_json::json!({
                "properties": [{"key": key, "op": {"op": "has_key"}}],
            }));
            assert!(validate(&c).is_ok(), "`{key}`: {:?}", validate(&c).err());
        }

        // The resource list does not leak into the edge container, nor the edge list into the
        // resource one: `updated` is an edge open key, `weight` a resource open key.
        let c = wire_walk(serde_json::json!({
            "properties": [{"key": "updated", "op": {"op": "has_key"}}],
        }));
        assert!(validate(&c).is_ok(), "{:?}", validate(&c).err());
        let c = selection_with_properties(vec![PropertyPredicate {
            key: "weight".to_string(),
            op: PropertyOp::HasKey,
        }]);
        assert!(validate(&c).is_ok(), "{:?}", validate(&c).err());
    }

    fn count_refusals(c: &Composition, reason: RefusalReason) -> usize {
        validate(c)
            .err()
            .unwrap_or_default()
            .iter()
            .filter(|e| e.reason == reason)
            .count()
    }

    /// The same predicate in each of the three places a predicate can sit.
    fn plans_with_predicate_in_every_source(
        p: PropertyPredicate,
    ) -> [(&'static str, Composition); 3] {
        let mut walk = act("w", ActName::FollowFrom, None);
        if let StageNode::Act(a) = &mut walk {
            a.inputs = vec![StageInput::Caller {
                relation: StageRelation::Seed,
                ids: IdSet {
                    kind: IdKind::Resource,
                    provenance: None,
                    ids: vec![Uuid::now_v7()],
                },
            }];
            a.edge_filter = Some(EdgeFilter {
                properties: vec![p.clone()],
                ..Default::default()
            });
        }
        [
            ("properties", plan_with_property(&p.key, p.op.clone())),
            (
                "resource_filter.properties",
                selection_with_properties(vec![p]),
            ),
            (
                "edge_filter.properties",
                plan_with_intention(vec![walk], vec!["w"]),
            ),
        ]
    }

    #[test]
    fn a_property_value_over_the_cap_is_refused_in_every_source_for_both_operators() {
        // The probe cap counts values, not bytes, so before this bound one value of any size
        // validated. Both operators bind a caller value into the predicate SQL, so both are bounded,
        // and in all three sources, since a bound on one source with another open is no bound.
        let over = value_of_bytes(MAX_PROPERTY_VALUE_BYTES + 1);
        let at = value_of_bytes(MAX_PROPERTY_VALUE_BYTES);
        let ops = |v: serde_json::Value| {
            [
                (
                    "contains",
                    PropertyOp::Contains {
                        values: vec![serde_json::json!("small"), v.clone()],
                    },
                ),
                (
                    "compare",
                    PropertyOp::Compare {
                        direction: OrdOp::Gte,
                        value: v,
                    },
                ),
            ]
        };
        for (op_name, op) in ops(over) {
            for (source, c) in plans_with_predicate_in_every_source(PropertyPredicate {
                key: "k".to_string(),
                op,
            }) {
                assert_eq!(
                    count_refusals(&c, RefusalReason::PropertyValueTooLarge),
                    1,
                    "a {op_name} value one byte over the cap in {source} was not refused"
                );
                let refusal = validate(&c)
                    .unwrap_err()
                    .into_iter()
                    .find(|e| e.reason == RefusalReason::PropertyValueTooLarge)
                    .unwrap();
                // The exact indexed path: every source's name contains "properties", so a bare
                // substring check could not tell them apart.
                assert!(
                    refusal.detail.contains(&format!("`{source}[0]`")) && refusal.detail.len() < 512,
                    "the refusal must name where the value sits and must not echo it; got {} bytes: {}",
                    refusal.detail.len(),
                    &refusal.detail[..refusal.detail.len().min(200)]
                );
            }
        }
        // At the cap is legal. Without this the assertions above could pass on an off-by-one.
        for (op_name, op) in ops(at) {
            for (source, c) in plans_with_predicate_in_every_source(PropertyPredicate {
                key: "k".to_string(),
                op,
            }) {
                assert_eq!(
                    count_refusals(&c, RefusalReason::PropertyValueTooLarge),
                    0,
                    "a {op_name} value exactly at the cap in {source} was refused"
                );
            }
        }
    }

    #[test]
    fn a_property_value_with_too_many_nested_elements_is_refused_however_few_its_bytes() {
        // A comparison costs probe nodes x stored nodes, so a small-byte value can still be an
        // expensive probe. Nodes are counted at every depth.
        let flat = |n: usize| serde_json::Value::Array(vec![serde_json::json!(0); n]);
        // `n / 2` objects of one member each: as many elements as members, so `n` nodes; the
        // over-cap case pushes one more element.
        let nested = |n: usize| serde_json::Value::Array(vec![serde_json::json!({"a": 0}); n / 2]);
        for (label, at, over) in [
            (
                "flat",
                flat(MAX_PROPERTY_VALUE_NODES),
                flat(MAX_PROPERTY_VALUE_NODES + 1),
            ),
            ("nested", nested(MAX_PROPERTY_VALUE_NODES), {
                let mut v = nested(MAX_PROPERTY_VALUE_NODES);
                v.as_array_mut().unwrap().push(serde_json::json!(0));
                v
            }),
        ] {
            assert_eq!(
                property_value_nodes(&at),
                MAX_PROPERTY_VALUE_NODES,
                "{label} fixture"
            );
            assert!(
                property_value_bytes(&over) < MAX_PROPERTY_VALUE_BYTES,
                "{label}: nodes, not bytes"
            );
            for op in [
                PropertyOp::Contains {
                    values: vec![over.clone()],
                },
                PropertyOp::Compare {
                    direction: OrdOp::Gte,
                    value: over.clone(),
                },
            ] {
                let c = selection_with_properties(vec![PropertyPredicate {
                    key: "k".to_string(),
                    op,
                }]);
                assert_eq!(
                    count_refusals(&c, RefusalReason::PropertyValueTooLarge),
                    1,
                    "a {label} value one node over the cap was not refused"
                );
            }
            let c = selection_with_properties(vec![PropertyPredicate {
                key: "k".to_string(),
                op: PropertyOp::Contains { values: vec![at] },
            }]);
            assert!(
                validate(&c).is_ok(),
                "a {label} value exactly at the node cap must validate"
            );
        }
    }

    #[test]
    fn property_values_past_the_composition_budget_are_refused() {
        // One container at the probe cap, every value at the per-value cap, is exactly the budget,
        // and is a plan this server runs.
        let full = PropertyPredicate {
            key: "k".to_string(),
            op: PropertyOp::Contains {
                values: (0..MAX_COMPOSITION_PROPERTY_VALUE_BYTES / MAX_PROPERTY_VALUE_BYTES)
                    .map(|_| value_of_bytes(MAX_PROPERTY_VALUE_BYTES))
                    .collect(),
            },
        };
        let at_budget = selection_with_properties(vec![full]);
        assert!(
            validate(&at_budget).is_ok(),
            "a plan exactly at the budget must validate: {:?}",
            validate(&at_budget).err()
        );

        // Three more bytes anywhere in the composition, here on a sibling stage, is past it.
        let mut over_budget = at_budget.clone();
        if let StageNode::Act(a) = &mut over_budget.stages[1] {
            a.properties.push(PropertyPredicate {
                key: "k".to_string(),
                op: PropertyOp::Contains {
                    values: vec![serde_json::json!("x")],
                },
            });
        }
        assert_eq!(
            count_refusals(&over_budget, RefusalReason::PropertyValueBudgetExceeded),
            1,
            "a composition three bytes past the predicate-value budget was not refused"
        );
    }

    /// A follow-from walk carrying `f` as its edge filter.
    fn walk_with_edge_filter(f: EdgeFilter) -> Composition {
        let mut walk = act("w", ActName::FollowFrom, None);
        if let StageNode::Act(a) = &mut walk {
            a.inputs = vec![StageInput::Caller {
                relation: StageRelation::Seed,
                ids: IdSet {
                    kind: IdKind::Resource,
                    provenance: None,
                    ids: vec![Uuid::now_v7()],
                },
            }];
            a.edge_filter = Some(f);
        }
        plan_with_intention(vec![walk], vec!["w"])
    }

    #[test]
    fn every_narrowing_string_over_its_cap_is_refused_and_at_its_cap_is_not() {
        // The count caps bound how many strings a stage carries, never how long each is; this is
        // the bound that makes "a legal plan always fits the body limit" hold through LENGTH too.
        // One row per field, so a field left out of the check fails here by name.
        type Build = fn(String) -> Composition;
        let rows: [(&str, usize, Build); 11] = [
            ("resource_filter.doc_type", MAX_FILTER_STRING_BYTES, |s| {
                selection_plan(ResourceFilter {
                    doc_type: vec![s],
                    ..Default::default()
                })
            }),
            ("resource_filter.tags", MAX_FILTER_STRING_BYTES, |s| {
                selection_plan(ResourceFilter {
                    tags: vec![s],
                    ..Default::default()
                })
            }),
            (
                "resource_filter.facets[].key",
                MAX_FILTER_STRING_BYTES,
                |s| {
                    selection_plan(ResourceFilter {
                        facets: vec![FacetPredicate {
                            key: s,
                            value: "v".to_string(),
                        }],
                        ..Default::default()
                    })
                },
            ),
            (
                "resource_filter.properties[].key",
                MAX_FILTER_STRING_BYTES,
                |s| {
                    selection_with_properties(vec![PropertyPredicate {
                        key: s,
                        op: PropertyOp::HasKey,
                    }])
                },
            ),
            ("resource_filter.stage", MAX_FILTER_STRING_BYTES, |s| {
                selection_plan(ResourceFilter {
                    stage: Some(s),
                    ..Default::default()
                })
            }),
            ("resource_filter.status", MAX_FILTER_STRING_BYTES, |s| {
                selection_plan(ResourceFilter {
                    status: Some(s),
                    ..Default::default()
                })
            }),
            ("resource_filter.owner", MAX_FILTER_STRING_BYTES, |s| {
                selection_plan(ResourceFilter {
                    owner: Some(s),
                    ..Default::default()
                })
            }),
            (
                "resource_filter.title_contains",
                MAX_TITLE_CONTAINS_BYTES,
                |s| {
                    selection_plan(ResourceFilter {
                        title_contains: Some(s),
                        ..Default::default()
                    })
                },
            ),
            ("edge_filter.labels", MAX_FILTER_STRING_BYTES, |s| {
                walk_with_edge_filter(EdgeFilter {
                    labels: vec![s],
                    ..Default::default()
                })
            }),
            (
                "edge_filter.properties[].key",
                MAX_FILTER_STRING_BYTES,
                |s| {
                    walk_with_edge_filter(EdgeFilter {
                        properties: vec![PropertyPredicate {
                            key: s,
                            op: PropertyOp::HasKey,
                        }],
                        ..Default::default()
                    })
                },
            ),
            ("properties[].key", MAX_FILTER_STRING_BYTES, |s| {
                plan_with_property(&s, PropertyOp::HasKey)
            }),
        ];
        // Several oversized strings in one list still refuse once, counted.
        let many = selection_plan(ResourceFilter {
            tags: vec!["x".repeat(MAX_FILTER_STRING_BYTES + 1); 50],
            ..Default::default()
        });
        let found: Vec<_> = validate(&many)
            .unwrap_err()
            .into_iter()
            .filter(|e| e.reason == RefusalReason::FilterStringTooLong)
            .collect();
        assert_eq!(found.len(), 1, "one refusal per field, not per string");
        assert!(found[0].detail.contains("50 over it"));

        for (field, limit, build) in rows {
            let over = build("x".repeat(limit + 1));
            assert_eq!(
                count_refusals(&over, RefusalReason::FilterStringTooLong),
                1,
                "`{field}` one byte over its cap was not refused"
            );
            let detail = validate(&over)
                .unwrap_err()
                .into_iter()
                .find(|e| e.reason == RefusalReason::FilterStringTooLong)
                .unwrap()
                .detail;
            assert!(
                detail.contains(field) && detail.len() < 512,
                "the refusal must name `{field}` and not echo the string; got {detail}"
            );
            assert_eq!(
                count_refusals(
                    &build("x".repeat(limit)),
                    RefusalReason::FilterStringTooLong
                ),
                0,
                "`{field}` exactly at its cap was refused"
            );
        }
    }

    #[test]
    fn empty_predicates_refuse_once_per_source_and_never_echo_the_key() {
        // The predicate count is capped in capability, after the shape pass, so a refusal per
        // predicate let a body of empty predicates become a larger refusal list. One per source
        // and kind bounds it; the key, which the caller chose, never appears in the detail.
        let key = "k".repeat(MAX_FILTER_STRING_BYTES + 1);
        let mut preds: Vec<PropertyPredicate> = (0..1000)
            .map(|_| PropertyPredicate {
                key: key.clone(),
                op: PropertyOp::Contains { values: vec![] },
            })
            .collect();
        preds.extend((0..1000).map(|_| PropertyPredicate {
            key: String::new(),
            op: PropertyOp::HasKey,
        }));
        let refusals = validate(&selection_with_properties(preds)).unwrap_err();
        for reason in [
            RefusalReason::EmptyContains,
            RefusalReason::EmptyPropertyKey,
        ] {
            let found: Vec<_> = refusals.iter().filter(|e| e.reason == reason).collect();
            assert_eq!(
                found.len(),
                1,
                "{reason:?} fired {} times for one source",
                found.len()
            );
            assert!(
                found[0].detail.contains("1000") && !found[0].detail.contains(&key),
                "{reason:?} must count and must not echo the key: {}",
                &found[0].detail[..found[0].detail.len().min(200)]
            );
        }
        assert!(
            refusals.iter().all(|e| !e.detail.contains(&key)),
            "no refusal may echo the caller's key"
        );
    }

    #[test]
    fn the_tombstone_redirect_and_an_unknown_act_never_echo_a_caller_string() {
        let key = "k".repeat(10_000);
        let mut c = plan_with_property(&key, PropertyOp::HasKey);
        if let StageNode::Act(a) = &mut c.stages[0] {
            let p = a.properties[0].clone();
            a.properties = vec![p; 1000];
        }
        let refusals = validate(&c).unwrap_err();
        let redirects: Vec<_> = refusals
            .iter()
            .filter(|e| e.detail.contains("filter container"))
            .collect();
        assert_eq!(
            redirects.len(),
            1,
            "one redirect for the field, not one per predicate"
        );
        assert!(redirects[0].detail.contains("the 999 after it"));
        assert!(
            refusals.iter().all(|e| !e.detail.contains(&key)),
            "a refusal echoed the key"
        );

        let act_name = "a".repeat(10_000);
        let mut c = a_legal_single_stage_plan_over(ActName::FindExact);
        if let StageNode::Act(a) = &mut c.stages[0] {
            a.act = ActName::Other(act_name.clone());
        }
        let refusals = validate(&c).unwrap_err();
        let unknown = refusals
            .iter()
            .find(|e| e.reason == RefusalReason::UnknownAct)
            .expect("an unknown act is refused");
        assert!(!unknown.detail.contains(&act_name) && unknown.detail.contains("10000 bytes"));

        // A short unknown name is still repeated back: it is what makes a typo fixable.
        let mut c = a_legal_single_stage_plan_over(ActName::FindExact);
        if let StageNode::Act(a) = &mut c.stages[0] {
            a.act = ActName::Other("find-exacct".to_string());
        }
        assert!(validate(&c)
            .unwrap_err()
            .iter()
            .any(|e| e.reason == RefusalReason::UnknownAct && e.detail.contains("`find-exacct`")));
    }

    #[test]
    fn an_over_long_list_is_refused_once_and_nothing_walks_its_entries() {
        // `returns`, a combine stage's `inputs` and an act's `inputs` must be distinct, so past their
        // legal length every per-entry check would answer with a refusal per entry.
        let base = a_legal_single_stage_plan_over(ActName::FindExact);

        let mut many_returns = base.clone();
        let one = many_returns.outcome.returns[0].clone();
        many_returns.outcome.returns = vec![one; 200_000];
        let refusals = validate(&many_returns).unwrap_err();
        assert_eq!(count_refusals(&many_returns, RefusalReason::ListTooLong), 1);
        assert!(
            refusals.len() <= 4,
            "a refusal per entry survived: {}",
            refusals.len()
        );

        let mut many_inputs = base.clone();
        if let StageNode::Act(a) = &mut many_inputs.stages[0] {
            a.inputs = vec![caller_ids(IdKind::Resource); 10_000];
        }
        let refusals = validate(&many_inputs).unwrap_err();
        assert_eq!(count_refusals(&many_inputs, RefusalReason::ListTooLong), 1);
        assert!(
            refusals.len() <= 4,
            "a refusal per input survived: {}",
            refusals.len()
        );
    }

    #[test]
    fn oversized_values_refuse_once_per_source() {
        // A value over the node cap is ~130 bytes, so a refusal each would amplify.
        let preds: Vec<PropertyPredicate> = (0..10_000)
            .map(|_| PropertyPredicate {
                key: "k".to_string(),
                op: PropertyOp::Contains {
                    values: vec![serde_json::Value::Array(vec![
                        serde_json::json!(0);
                        MAX_PROPERTY_VALUE_NODES + 1
                    ])],
                },
            })
            .collect();
        let c = selection_with_properties(preds);
        assert_eq!(count_refusals(&c, RefusalReason::PropertyValueTooLarge), 1);
        let detail = validate(&c)
            .unwrap_err()
            .into_iter()
            .find(|e| e.reason == RefusalReason::PropertyValueTooLarge)
            .unwrap()
            .detail;
        assert!(
            detail.contains("10000 in `resource_filter.properties`"),
            "{detail}"
        );
    }

    #[test]
    fn an_unknown_id_kind_is_not_echoed() {
        let kind = "k".repeat(100_000);
        let mut c = a_legal_single_stage_plan_over(ActName::FindExact);
        if let StageNode::Act(a) = &mut c.stages[0] {
            let mut input = caller_ids(IdKind::Resource);
            if let StageInput::Caller { ids, .. } = &mut input {
                ids.kind = IdKind::Other(kind.clone());
            }
            a.inputs = vec![input];
        }
        let refusals = validate(&c).unwrap_err();
        assert!(!refusals.is_empty());
        assert!(
            refusals.iter().all(|e| !e.detail.contains(&kind)),
            "a refusal echoed the kind"
        );
    }

    #[test]
    fn caller_text_is_budgeted_at_the_most_expansive_encoding() {
        // `<` is one byte to serde and six to Go's encoder; the budget counts six. Stages of
        // 256-character `<` tags are small to serde and large on that wire.
        let stages = |n: usize| -> Composition {
            let mut nodes: Vec<StageNode> = (0..n)
                .map(|i| {
                    let mut node = act(&format!("sel{i}"), ActName::FindResourcesWith, None);
                    if let StageNode::Act(a) = &mut node {
                        a.resource_filter = Some(ResourceFilter {
                            tags: vec!["<".repeat(MAX_FILTER_STRING_BYTES); MAX_FILTER_VALUES],
                            ..Default::default()
                        });
                    }
                    node
                })
                .collect();
            let mut sink = act("hits", ActName::FindExact, None);
            if let StageNode::Act(a) = &mut sink {
                a.inputs = vec![StageInput::Upstream {
                    relation: StageRelation::Bound,
                    stage: StageName::parse("sel0").unwrap(),
                }];
            }
            nodes.push(sink);
            plan(nodes, vec!["hits"])
        };
        // Per stage: 256 tags x 256 characters x 6 bytes = 393,216 worst-case bytes. The sink's
        // question counts too, so "under" is the most tag stages that fit beside it, and one more
        // is over by construction rather than by however much slack the budget happens to leave.
        let per_stage = MAX_FILTER_VALUES * MAX_FILTER_STRING_BYTES * 6;
        let question = match act("hits", ActName::FindExact, None) {
            StageNode::Act(a) => a.intention.map_or(0, |i| {
                crate::types::query::filter::worst_case_string_bytes(&i.query)
            }),
            StageNode::Combine(_) => unreachable!("act builds an act"),
        };
        let under = (MAX_COMPOSITION_TEXT_BYTES - question) / per_stage;
        assert!(under >= 1, "the budget fits at least one tag stage");
        assert_eq!(
            count_refusals(&stages(under), RefusalReason::TextBudgetExceeded),
            0
        );
        assert_eq!(
            count_refusals(&stages(under + 1), RefusalReason::TextBudgetExceeded),
            1
        );
        // And the serde encoding of the over-budget plan is far smaller: counting the minimal
        // encoding instead would not have refused it.
        let serde_bytes = serde_json::to_vec(&stages(under + 1)).unwrap().len();
        assert!(
            serde_bytes < MAX_COMPOSITION_TEXT_BYTES / 2,
            "{serde_bytes}"
        );
    }

    #[test]
    fn a_facet_value_is_bounded_and_budgeted_as_a_property_value() {
        let with_facet_value = |v: String| {
            selection_plan(ResourceFilter {
                facets: vec![FacetPredicate {
                    key: "k".to_string(),
                    value: v,
                }],
                ..Default::default()
            })
        };
        assert_eq!(
            count_refusals(
                &with_facet_value("x".repeat(MAX_PROPERTY_VALUE_BYTES + 1)),
                RefusalReason::PropertyValueTooLarge
            ),
            1,
            "a facet value one byte over the per-value cap was not refused"
        );
        assert!(validate(&with_facet_value("x".repeat(MAX_PROPERTY_VALUE_BYTES))).is_ok());

        // The budget counts it. `contains` values one byte short of the budget validate on their
        // own; a two-byte facet value, well inside its own cap, is what tips the composition past.
        let mut values: Vec<serde_json::Value> =
            (0..MAX_COMPOSITION_PROPERTY_VALUE_BYTES / MAX_PROPERTY_VALUE_BYTES - 1)
                .map(|_| value_of_bytes(MAX_PROPERTY_VALUE_BYTES))
                .collect();
        values.push(value_of_bytes(MAX_PROPERTY_VALUE_BYTES - 1));
        let short_of_budget = selection_with_properties(vec![PropertyPredicate {
            key: "k".to_string(),
            op: PropertyOp::Contains { values },
        }]);
        assert_eq!(
            count_refusals(&short_of_budget, RefusalReason::PropertyValueBudgetExceeded),
            0
        );
        let mut tipped = short_of_budget.clone();
        if let StageNode::Act(a) = &mut tipped.stages[0] {
            a.resource_filter
                .as_mut()
                .unwrap()
                .facets
                .push(FacetPredicate {
                    key: "k".to_string(),
                    value: "xx".to_string(),
                });
        }
        assert_eq!(
            count_refusals(&tipped, RefusalReason::PropertyValueBudgetExceeded),
            1,
            "the facet value was not counted toward the composition budget"
        );
    }

    /// An RFC 3339 instant, for the time-range tests.
    fn at(s: &str) -> chrono::DateTime<chrono::Utc> {
        chrono::DateTime::parse_from_rfc3339(s)
            .expect("a fixed timestamp")
            .with_timezone(&chrono::Utc)
    }

    /// The three ways a range can be bounded: below only, above only, and both.
    fn the_three_ranges() -> [(&'static str, TimeRange); 3] {
        [
            (
                "from only",
                TimeRange {
                    from: Some(at("2026-01-01T00:00:00Z")),
                    until: None,
                },
            ),
            (
                "until only",
                TimeRange {
                    from: None,
                    until: Some(at("2026-07-01T00:00:00+02:00")),
                },
            ),
            (
                "both",
                TimeRange {
                    from: Some(at("2026-01-01T00:00:00Z")),
                    until: Some(at("2026-07-01T00:00:00Z")),
                },
            ),
        ]
    }

    /// **A `created` or `updated` range, bounded at either end or both, is admitted on both
    /// selection-shaped acts, by the full pass and by `validate_shape`** — the second is what
    /// `temper query --check` runs, so `--check` admits a plan the server answers.
    #[test]
    fn a_time_range_bounded_at_either_end_or_both_is_admitted_by_both_passes() {
        for (case, range) in the_three_ranges() {
            for field in ["created", "updated"] {
                let f = match field {
                    "created" => ResourceFilter {
                        created: Some(range.clone()),
                        ..Default::default()
                    },
                    _ => ResourceFilter {
                        updated: Some(range.clone()),
                        ..Default::default()
                    },
                };
                let mut list = list_stage("rows", None);
                if let StageNode::Act(inv) = &mut list {
                    inv.resource_filter = Some(f.clone());
                }
                for (act, c) in [
                    ("find-resources-with", selection_plan(f)),
                    ("list-resources-with", plan(vec![list], vec!["rows"])),
                ] {
                    assert!(
                        validate(&c).is_ok(),
                        "{act}, `{field}` {case}: {:?}",
                        validate(&c).err()
                    );
                    assert_eq!(
                        super::validate_shape(&c),
                        vec![],
                        "{act}, `{field}` {case}: `--check` must admit it"
                    );
                }
            }
        }
    }

    /// **An inverted range is refused by name, never answered empty** — `from` after `until`, and
    /// `from` equal to `until` as the store reads them, which `[from, until)` also leaves empty. By both passes, one
    /// refusal per range, naming the range.
    #[test]
    fn an_inverted_time_range_is_refused_naming_the_range() {
        for (from, until) in [
            ("2026-07-01T00:00:00Z", "2026-01-01T00:00:00Z"),
            ("2026-07-01T00:00:00Z", "2026-07-01T02:00:00+02:00"),
            // Distinct only below the microsecond, so the store reads both ends as one instant.
            (
                "2026-07-01T00:00:00.0000005Z",
                "2026-07-01T00:00:00.0000009Z",
            ),
        ] {
            let inverted = TimeRange {
                from: Some(at(from)),
                until: Some(at(until)),
            };
            let c = selection_plan(ResourceFilter {
                created: Some(inverted.clone()),
                updated: Some(inverted),
                ..Default::default()
            });
            for (pass, errs) in [
                ("validate", validate(&c).expect_err("must refuse")),
                ("validate_shape", super::validate_shape(&c)),
            ] {
                let hit: Vec<_> = errs
                    .iter()
                    .filter(|e| e.reason == RefusalReason::InvertedRange)
                    .collect();
                assert_eq!(
                    hit.len(),
                    2,
                    "{pass}, {from}..{until}: one per range: {errs:?}"
                );
                for (r, field) in hit.iter().zip(["created", "updated"]) {
                    assert!(
                        r.detail
                            .starts_with(&format!("`resource_filter.{field}` runs from ")),
                        "{pass}: the detail names the range: {}",
                        r.detail
                    );
                }
            }
        }
        // The wire name a client matches on.
        assert_eq!(
            serde_json::to_value(RefusalReason::InvertedRange).unwrap(),
            serde_json::json!("inverted_range")
        );
    }

    /// **A range end earlier than the store can hold is refused by name**, at 4714-11-24 BC minus
    /// one microsecond, by both passes, and read from the wire as a caller writes it. The earliest
    /// storable instant itself is admitted, and chrono's latest instant is below the store's upper
    /// bound, so no upper check is needed.
    #[test]
    fn a_range_end_the_store_cannot_hold_is_refused_naming_the_end() {
        let before: TimeRange = serde_json::from_value(serde_json::json!({
            "from": "-4713-11-23T23:59:59.999999Z",
            "until": "-5000-01-01T00:00:00Z",
        }))
        .expect("a negative year parses from the wire");
        let c = selection_plan(ResourceFilter {
            updated: Some(before),
            ..Default::default()
        });
        for (pass, errs) in [
            ("validate", validate(&c).expect_err("must refuse")),
            ("validate_shape", super::validate_shape(&c)),
        ] {
            let hit: Vec<_> = errs
                .iter()
                .filter(|e| e.reason == RefusalReason::TimestampOutOfRange)
                .collect();
            assert_eq!(hit.len(), 2, "{pass}: one per end: {errs:?}");
            assert!(
                hit[0]
                    .detail
                    .starts_with("`resource_filter.updated.from` is -4713-11-23T23:59:59.999999"),
                "{pass}: {}",
                hit[0].detail
            );
            assert!(
                hit[1]
                    .detail
                    .starts_with("`resource_filter.updated.until` is -5000-01-01"),
                "{pass}: {}",
                hit[1].detail
            );
        }

        // The earliest storable instant is admitted.
        let c = selection_plan(ResourceFilter {
            created: Some(TimeRange {
                from: Some(crate::types::query::filter::earliest_storable_timestamp()),
                until: None,
            }),
            ..Default::default()
        });
        assert!(validate(&c).is_ok(), "{:?}", validate(&c).err());
        assert_eq!(
            crate::types::query::filter::earliest_storable_timestamp().to_rfc3339(),
            "-4713-11-24T00:00:00+00:00"
        );
        // timestamptz stores through 294276 AD; chrono's latest instant is earlier.
        assert!(chrono::Datelike::year(&chrono::DateTime::<chrono::Utc>::MAX_UTC) < 294_276);
        assert_eq!(
            serde_json::to_value(RefusalReason::TimestampOutOfRange).unwrap(),
            serde_json::json!("timestamp_out_of_range")
        );
    }

    /// **A resource predicate on `created` or `updated` is refused by name, never answered.**
    ///
    /// Both are columns, never property rows, so a predicate on either matched nothing and the
    /// door answered `empty`: a caller asking "created after X" was told "none" for a question
    /// never asked. Every operator is refused, in both the full pass and `validate_shape`, which
    /// is what `temper query --check` runs.
    #[test]
    fn a_resource_predicate_on_a_column_is_refused_naming_the_field() {
        let ops = || {
            [
                PropertyOp::Compare {
                    direction: crate::types::query::filter::OrdOp::Gte,
                    value: serde_json::json!("2026-07-01"),
                },
                PropertyOp::HasKey,
                PropertyOp::Contains {
                    values: vec![serde_json::json!("2026-07-01")],
                },
            ]
        };
        for field in ["created", "updated", "temper-created", "temper-updated"] {
            for op in ops() {
                let c = selection_with_properties(vec![PropertyPredicate {
                    key: field.to_string(),
                    op: op.clone(),
                }]);
                for (pass, errs) in [
                    ("validate", validate(&c).expect_err("must refuse")),
                    ("validate_shape", super::validate_shape(&c)),
                ] {
                    let hit: Vec<_> = errs
                        .iter()
                        .filter(|e| e.reason == RefusalReason::ColumnNotAProperty)
                        .collect();
                    assert_eq!(hit.len(), 1, "{pass}, `{field}` {op:?}: got {errs:?}");
                    assert!(
                        hit[0].detail.starts_with(&format!(
                            "`{field}` is read as a property here, but it is"
                        )),
                        "{pass}: the detail names the field and where it lives: {}",
                        hit[0].detail
                    );
                    assert!(
                        hit[0].detail.contains("a column of every resource"),
                        "{pass}: {}",
                        hit[0].detail
                    );
                    // The detail points at the range that does narrow by the column.
                    let range = if field.ends_with("created") {
                        "`resource_filter.created`"
                    } else {
                        "`resource_filter.updated`"
                    };
                    assert!(
                        hit[0]
                            .detail
                            .contains(&format!("Narrow by it with the range {range}")),
                        "{pass}: the detail names {range}: {}",
                        hit[0].detail
                    );
                }
            }
        }

        // Two predicates on one field are one refusal, counted; two fields are two.
        let c = selection_with_properties(
            ["created", "created", "updated"]
                .into_iter()
                .map(|k| PropertyPredicate {
                    key: k.to_string(),
                    op: PropertyOp::HasKey,
                })
                .collect(),
        );
        assert_eq!(count_refusals(&c, RefusalReason::ColumnNotAProperty), 2);
        let errs = validate(&c).expect_err("must refuse");
        let created = errs
            .iter()
            .find(|e| e.detail.starts_with("`created`"))
            .expect("a refusal for `created`");
        assert!(
            created.detail.contains(
                "2 in `resource_filter.properties` name it, the first \
                 `resource_filter.properties[0]`"
            ),
            "the detail counts the predicates and names the first: {}",
            created.detail
        );

        // Controls: the fields left alone still validate — `title`, `status` and `date` are live
        // open keys, `doc_type` is a property row, and a near-miss key is just an open key.
        for key in [
            "title",
            "doc_type",
            "status",
            "date",
            "temper-stage",
            "created_at",
        ] {
            assert!(
                validate(&selection_with_properties(vec![PropertyPredicate {
                    key: key.to_string(),
                    op: PropertyOp::HasKey,
                }]))
                .is_ok(),
                "`{key}` must stay a property predicate"
            );
        }
    }

    #[test]
    fn a_malformed_predicate_inside_a_container_is_refused_too() {
        // **The gap this half surfaced** `[fixed — 2026-08-15]`. The shape pass read only
        // `inv.properties`, written when that was the only place a predicate could sit. So a
        // container predicate with an empty key or an empty `contains` passed shape validation
        // entirely and COMPILED — to `property_key = ''`, or to an `EXISTS` over an empty array.
        // Both narrow to nothing silently, which is exactly what these two refusals exist to
        // prevent.
        //
        // It matters more now than when it shipped: with both containers built and the invocation
        // field refused outright, checking only the tombstone would leave `EmptyPropertyKey` and
        // `EmptyContains` firing ONLY where no predicate can apply.
        for (label, op, key) in [
            ("an empty key", PropertyOp::HasKey, ""),
            (
                "an empty contains",
                PropertyOp::Contains { values: vec![] },
                "derived_from",
            ),
        ] {
            let c = selection_with_properties(vec![PropertyPredicate {
                key: key.to_string(),
                op,
            }]);
            assert!(
                validate(&c).is_err(),
                "{label} inside resource_filter.properties was accepted"
            );
        }

        // The edge container, which is where the gap actually shipped.
        let mut node = act("w", ActName::FollowFrom, None);
        if let StageNode::Act(a) = &mut node {
            a.inputs = vec![StageInput::Caller {
                relation: StageRelation::Seed,
                ids: IdSet {
                    kind: IdKind::Resource,
                    provenance: None,
                    ids: vec![Uuid::now_v7()],
                },
            }];
            a.edge_filter = Some(EdgeFilter {
                properties: vec![PropertyPredicate {
                    key: String::new(),
                    op: PropertyOp::HasKey,
                }],
                ..Default::default()
            });
        }
        let c = plan_with_intention(vec![node], vec!["w"]);
        assert!(
            validate(&c).is_err(),
            "an empty key inside edge_filter.properties was accepted"
        );

        // Positive control: the same containers with a well-formed predicate validate, so the
        // errors above are the shape checks and not the plans being broken some other way.
        assert!(validate(&selection_with_properties(vec![PropertyPredicate {
            key: "derived_from".to_string(),
            op: PropertyOp::Contains {
                values: vec![serde_json::json!("spec-a")],
            },
        }]))
        .is_ok());
    }

    #[test]
    fn the_per_candidate_cap_counts_facets_and_open_key_predicates_together() {
        // `[2026-08-15]` The cap bounds the SECOND FACTOR of `|candidates| x |predicates|`, and
        // both of these walk the same candidate rows — so their costs ADD. Capping each at 32
        // separately would double the ceiling by omission rather than by anyone.
        let facets = |n: usize| -> Vec<FacetPredicate> {
            (0..n)
                .map(|i| FacetPredicate {
                    key: format!("k{i}"),
                    value: "v".to_string(),
                })
                .collect()
        };
        let props = |n: usize| -> Vec<PropertyPredicate> {
            (0..n)
                .map(|i| PropertyPredicate {
                    key: format!("p{i}"),
                    op: PropertyOp::HasKey,
                })
                .collect()
        };

        let errs = validate(&selection_plan(ResourceFilter {
            facets: facets(20),
            properties: props(20),
            ..Default::default()
        }))
        .expect_err("40 = 20 + 20 exceeds the cap");
        assert!(
            errs.iter()
                .any(|e| e.reason == RefusalReason::FilterNotApplicable
                    && e.detail.contains("per-row predicates")),
            "the sum must cross the cap even though neither field does alone; got {errs:?}"
        );

        // Neither alone crosses it, which is what makes the assertion above about the SUM rather
        // than about either list being long.
        for (label, f) in [
            (
                "facets alone",
                ResourceFilter {
                    facets: facets(20),
                    ..Default::default()
                },
            ),
            (
                "open-key alone",
                ResourceFilter {
                    properties: props(20),
                    ..Default::default()
                },
            ),
        ] {
            assert!(
                validate(&selection_plan(f)).is_ok(),
                "{label} is under the cap and must be admitted"
            );
        }
    }

    #[test]
    fn a_long_value_list_is_capped_even_when_the_predicate_count_is_tiny() {
        // **The hole the predicate cap left, closed** `[2026-08-15, found in review]`. ONE predicate
        // is far under `MAX_PER_CANDIDATE_PREDICATES`, and its value list is what actually
        // multiplies the read: the fragment's inner `EXISTS` short-circuits only on a MATCH, so a
        // list that all misses is scanned in full for every row carrying the key.
        //
        // Measured on prod: one predicate with 2,000 non-matching values against `doc_type` (3,761
        // live rows) ran 1,628 ms and discarded 2,507,333 join-filter rows, against ~33 ms for the
        // same predicate carrying one value. The old cap admitted 32 of those.
        let errs = validate(&selection_plan(ResourceFilter {
            properties: vec![PropertyPredicate {
                key: "derived_from".to_string(),
                op: PropertyOp::Contains {
                    values: (0..300)
                        .map(|i| serde_json::json!(format!("miss-{i}")))
                        .collect(),
                },
            }],
            ..Default::default()
        }))
        .expect_err("300 probes exceeds the probe cap even though 1 predicate does not");
        assert!(
            errs.iter()
                .any(|e| e.reason == RefusalReason::FilterNotApplicable
                    && e.detail.contains("probes per candidate")),
            "the probe cap must fire on the VALUE count, not the predicate count; got {errs:?}"
        );

        // Under the probe cap, the same single predicate is admitted — so the refusal above is the
        // list length and not the predicate merely existing.
        assert!(validate(&selection_plan(ResourceFilter {
            properties: vec![PropertyPredicate {
                key: "derived_from".to_string(),
                op: PropertyOp::Contains {
                    values: (0..20)
                        .map(|i| serde_json::json!(format!("v-{i}")))
                        .collect(),
                },
            }],
            ..Default::default()
        }))
        .is_ok());

        // `has_key` counts as ONE probe rather than zero — otherwise a caller pads the predicate
        // list for free against the other cap.
        assert!(validate(&selection_plan(ResourceFilter {
            properties: (0..10)
                .map(|i| PropertyPredicate {
                    key: format!("k{i}"),
                    op: PropertyOp::HasKey,
                })
                .collect(),
            ..Default::default()
        }))
        .is_ok());
    }

    #[test]
    fn a_malformed_predicate_refusal_names_which_container_it_came_from() {
        // `[2026-08-15, found in review]` With one source a bare "a property predicate needs a key"
        // identified the field by elimination. With three it does not — and a caller with a
        // malformed predicate in TWO containers on one stage would receive two byte-identical
        // refusals and no way to tell which to fix.
        let mut node = act("w", ActName::FollowFrom, None);
        if let StageNode::Act(a) = &mut node {
            a.inputs = vec![StageInput::Caller {
                relation: StageRelation::Seed,
                ids: IdSet {
                    kind: IdKind::Resource,
                    provenance: None,
                    ids: vec![Uuid::now_v7()],
                },
            }];
            a.edge_filter = Some(EdgeFilter {
                properties: vec![PropertyPredicate {
                    key: String::new(),
                    op: PropertyOp::HasKey,
                }],
                ..Default::default()
            });
            a.properties = vec![PropertyPredicate {
                key: String::new(),
                op: PropertyOp::HasKey,
            }];
        }
        let errs = validate(&plan_with_intention(vec![node], vec!["w"])).expect_err("both refuse");
        let details: Vec<&str> = errs
            .iter()
            .filter(|e| e.reason == RefusalReason::EmptyPropertyKey)
            .map(|e| e.detail.as_str())
            .collect();
        assert_eq!(details.len(), 2, "one per source; got {details:?}");
        // The tombstone's is `` `properties[0]` `` and the container's is
        // `` `edge_filter.properties[0]` ``. Matched on the backtick-anchored prefix, because the
        // container's spelling CONTAINS the tombstone's — a naive `contains` passes for both and
        // would not notice the two collapsing back into one.
        assert!(
            details
                .iter()
                .any(|d| d.contains("`edge_filter.properties[0]`"))
                && details
                    .iter()
                    .any(|d| d.contains("`properties[0]`") && !d.contains("edge_filter")),
            "each refusal must name its own source; got {details:?}"
        );
        // And they must not be byte-identical, which is the whole finding.
        assert_ne!(details[0], details[1]);
    }

    // ---- Task 8: the reachability gap -------------------------------------------------------

    #[test]
    fn a_served_act_this_builder_has_no_fragment_for_refuses_honestly() {
        // `[amended at beat D — 2026-08-08]` The subject was `find-exact`, and this test's own
        // comment predicted it would "go RED at beat D, when the find acts acquire fragments". It
        // did: `search_exact` now maps to `query_find_exact`, so `find-exact` is reachable and no
        // longer refuses.
        //
        // The PROPERTY is unchanged and still needs a subject, so it moves to `substantiate` —
        // `Served`, with a real mechanic (`resource_standing_shape`), for which this builder emits
        // no fragment. `NotImplemented` would be FALSE about it (it is served); the honest refusal
        // is the existence-vs-reachability distinction `BuildState` cannot draw.
        //
        // Re-pointing rather than deleting is the point: had this test simply been removed when it
        // went red, beat D would have retired the only witness that the two refusals stay distinct.
        let errs = validate(&plan(
            vec![act("hits", ActName::Substantiate, None)],
            vec!["hits"],
        ))
        .unwrap_err();
        assert!(
            errs.iter()
                .any(|e| e.reason == RefusalReason::NotSeparablyReachable),
            "a served act with no fragment must not be reported as unbuilt; got: {errs:?}"
        );
    }

    #[test]
    fn survey_no_longer_refuses_statically() {
        // `[2026-08-16]` This was `an_act_whose_fragment_takes_arguments_no_slot_supplies_refuses_statically`,
        // and it asserted survey refused as `NotSeparablyReachable` because `wayfind_region_scores`
        // takes a `p_lens` no slot supplies. The `p_lens` blocker is settled: `NULL` is correct, not
        // just a default — the lens is a clustering-time parameter, and `NULL` at query time reads
        // the baked salience. The `query_survey` wrapper (migration 20260816000020) passes it as a
        // constant. Survey is now in `CALLABLE_FRAGMENTS` and `registry.rs` declares `Serves` at
        // all three doors.
        //
        // Re-pointed rather than deleted, same reason the `substantiate` test above was: had this
        // been removed when it went red, the witness that survey stopped refusing for a GOOD reason
        // (the `p_lens` settlement + the wrapper) would have retired. The assertion follows the act
        // out of the unreachable set: survey with an intention validates CLEAN.
        //
        // The plan needs an intention on the survey stage, because survey requires one (same as
        // the find acts). Without a query, survey collapses into `cogmap_read(shape)`, which
        // already serves pure orientation.
        let mut node = act("hits", ActName::Survey, Some(caller_ids(IdKind::Cogmap)));
        if let StageNode::Act(a) = &mut node {
            a.intention = Some(Intention {
                query: "salience".to_string(),
                embedding: Some(vec![0.1; MAX_EMBEDDING_DIM]),
            });
        }
        let c = plan(vec![node], vec!["hits"]);
        validate(&c).expect("survey with an intention must validate clean now");
    }

    /// The other half of the flip above: **`follow-from` no longer refuses**, and the reason it
    /// stopped is the one the map records rather than a general loosening `[2026-08-14]`.
    ///
    /// Without this, the test above could be made to pass by deleting an act from a list, and
    /// nothing would notice that the act had become reachable for a bad reason — or not at all.
    #[test]
    fn a_predicate_on_the_invocation_is_redirected_to_both_containers() {
        // **The `properties` refusal is now ONE arm** `[2026-08-15]`. It was two — an edge arm that
        // redirected and a resource arm that flatly declined — and the pair existed because the
        // arms retired independently. They have both retired now, so a split would be a
        // distinction with nothing behind it.
        //
        // The predecessor test predicted exactly this: *"If a later edit gives this arm a redirect
        // too, that is a capability claim and this test is what makes it a deliberate one."* It is
        // a capability claim, and it is deliberate — `ResourceFilter::properties` applies through
        // `__temper_ungated_find_resources_with`'s `p_properties` (`20260815000040`).
        //
        // Asserted on the MESSAGE rather than only the reason, because the reason
        // (`FilterNotApplicable`) is the same one the flat decline gave: a test reading only the
        // discriminant cannot tell a redirect from a dead end, and would pass unchanged if this
        // arm were reverted.
        let c = plan_with_property("confidence", PropertyOp::HasKey);
        let errs = validate(&c).expect_err("still refused");
        let detail = errs
            .iter()
            .find(|e| e.reason == RefusalReason::FilterNotApplicable)
            .map(|e| e.detail.clone())
            .expect("a FilterNotApplicable refusal");
        // Both containers, because the subject tag that would have picked one is deleted.
        assert!(
            detail.contains("resource_filter.properties")
                && detail.contains("edge_filter.properties"),
            "the refusal must name both containers; got {detail}"
        );
        assert!(
            detail.contains("confidence"),
            "and name the predicate it is redirecting; got {detail}"
        );
        // The flat decline is gone, not merely reworded. It said the door "does not yet apply
        // property predicates", which is now false on both halves — a refusal outliving the
        // limitation it describes is worse than no refusal, because it teaches a caller that a
        // capability is missing when it is there.
        assert!(
            !detail.contains("does not yet apply"),
            "the flat decline outlived the limitation it described; got {detail}"
        );
    }

    #[test]
    fn the_selection_act_admits_a_property_predicate_in_its_resource_filter() {
        // The capability this half adds, stated as the ABSENCE of a refusal — the container is
        // reachable through `validate`, which is the layer that used to refuse it outright. Sixty-
        // seven of the seventy live property keys had no narrowing on any act before this.
        let c = selection_with_properties(vec![PropertyPredicate {
            key: "derived_from".to_string(),
            op: PropertyOp::Contains {
                values: vec![serde_json::json!("spec-a")],
            },
        }]);
        assert!(
            validate(&c).is_ok(),
            "the open-key container must be admitted on the act that applies it: {:?}",
            validate(&c).err()
        );
    }

    #[test]
    fn an_open_key_predicate_is_still_refused_on_an_act_that_does_not_select() {
        // The container is a parameter of ONE act. Carried on a find act it would narrow nothing,
        // and a narrowing that narrows nothing is the silent substitution this contract exists to
        // remove — so it is declined by name, pointing at the act that does apply it.
        let mut node = act("s", ActName::FindExact, Some(caller_ids(IdKind::Resource)));
        if let StageNode::Act(a) = &mut node {
            a.resource_filter = Some(ResourceFilter {
                properties: vec![PropertyPredicate {
                    key: "derived_from".to_string(),
                    op: PropertyOp::HasKey,
                }],
                ..Default::default()
            });
        }
        let c = plan_with_intention(vec![node], vec!["s"]);
        let errs = validate(&c).expect_err("a find act does not select");
        assert!(
            errs.iter()
                .any(|e| e.reason == RefusalReason::FilterNotApplicable
                    && e.detail.contains("`properties`")
                    && e.detail.contains("find-resources-with")),
            "the refusal must name the field and the act that applies it; got {errs:?}"
        );
    }

    #[test]
    fn the_act_that_walks_edges_admits_a_property_predicate_in_its_edge_filter() {
        // The capability this change adds, stated as the absence of a refusal — the container is
        // reachable through `validate`, which is the layer that used to refuse it unconditionally.
        //
        // **This asserts reachability, NOT that the predicate narrows anything.** The narrowing is
        // witnessed against a real database, by a test that CREATES an edge-owned property, because
        // zero of them exist in this deployment and a wire-level green here would prove only that
        // the plan validates.
        let mut node = act("s", ActName::FollowFrom, None);
        if let StageNode::Act(a) = &mut node {
            a.edge_filter = Some(EdgeFilter {
                edge_kinds: vec![],
                labels: vec![],
                properties: vec![PropertyPredicate {
                    key: "confidence".to_string(),
                    op: PropertyOp::Contains {
                        values: vec![serde_json::json!("high")],
                    },
                }],
            });
        }
        if let Err(errs) = validate(&plan_with_intention(vec![node], vec!["s"])) {
            assert!(
                !errs
                    .iter()
                    .any(|e| e.reason == RefusalReason::FilterNotApplicable),
                "an edge property predicate on the one act that traverses edges is admitted; \
                 got {errs:?}"
            );
        }
    }

    #[test]
    fn a_walk_caps_the_edge_property_predicates_that_multiply_per_edge_cost() {
        // Same cost shape as `facets`, so the same cap — spec §9 says it "becomes theirs". Each
        // predicate is a nested `NOT EXISTS` evaluated once per candidate EDGE, so the list is a
        // multiplier an authenticated caller chooses. `edge_kinds` and `labels` are `= ANY` and one
        // operation whatever their length, which is why neither is capped and this is not.
        let over = |n: usize| {
            let mut node = act("s", ActName::FollowFrom, None);
            if let StageNode::Act(a) = &mut node {
                a.edge_filter = Some(EdgeFilter {
                    edge_kinds: vec![],
                    labels: vec![],
                    properties: (0..n)
                        .map(|i| PropertyPredicate {
                            key: format!("k{i}"),
                            op: PropertyOp::HasKey,
                        })
                        .collect(),
                });
            }
            validate(&plan_with_intention(vec![node], vec!["s"]))
        };
        // The bite probe: one under the cap must NOT refuse, or the assertion below would pass
        // against a rule that refuses everything.
        assert!(
            over(32).is_ok() || !refuses_with(&over(32), "per-edge predicates"),
            "32 is admitted"
        );
        assert!(
            refuses_with(&over(33), "at most 32 per-edge predicates"),
            "33 is refused"
        );
        // **The refusal still says WHICH container refused** `[2026-08-15]`. Both caps render from
        // one body now, and the failure mode of parameterizing a message is a shared string that
        // refuses correctly and leaves a caller with two containers on one stage unable to tell
        // which to fix. `walk` and `edge` are the two nouns that carry it.
        assert!(
            refuses_with(&over(33), "a walk admits")
                && refuses_with(&over(33), "every candidate edge"),
            "the edge cap names the walk and its candidate, rather than refusing in a voice the \
             resource container could also have spoken"
        );
        // No facet breakdown: `EdgeFilter` has no facet axis, so rendering "(0 facet, N open-key)"
        // would offer a caller a field that does not exist on the container that refused.
        assert!(
            !refuses_with(&over(33), "facet"),
            "the edge refusal names no facet count"
        );
    }

    /// Whether a validation outcome carries a `FilterNotApplicable` whose detail contains `needle`.
    fn refuses_with<T>(out: &Result<T, Vec<PlanRefusal>>, needle: &str) -> bool {
        out.as_ref().err().is_some_and(|errs| {
            errs.iter().any(|e| {
                e.reason == RefusalReason::FilterNotApplicable && e.detail.contains(needle)
            })
        })
    }

    #[test]
    fn follow_from_is_no_longer_refused_as_unreachable() {
        let c = a_legal_single_stage_plan_over(ActName::FollowFrom);
        if let Err(errs) = validate(&c) {
            assert!(
                !errs
                    .iter()
                    .any(|e| e.reason == RefusalReason::NotSeparablyReachable),
                "`query_follow_from` is in CALLABLE_FRAGMENTS, so this surface can emit it; \
                 got {errs:?}"
            );
        }
    }

    // ---- The relation moved onto the edge ---------------------------------------------------

    #[test]
    fn asking_an_act_to_reach_beyond_a_set_it_can_only_narrow_within_is_refused() {
        // The negative face of carrying the relation on the wire at all.
        //
        // **The argument for it used to be principle and is now also FORCE** `[2026-08-14]`. This
        // read: "across the seven acts `accepts_bounds` and `accepts_seeds` are DISJOINT, so the
        // relation is fully determined by the act and could have been derived — and deriving it is
        // precisely the mistake." They are no longer disjoint: `follow-from` accepts a `Resource`
        // seed AND a `Resource` bound, and carries both at once. So a derived relation is not
        // merely wrong in principle, it is now unable to answer — which is worth recording, because
        // a design decision taken on principle and later vindicated by necessity is one nobody
        // should have to re-argue. A
        // caller writing `seed` against `find-exact` asked to reach BEYOND their set; `find-exact`
        // can only narrow within one. Derived, this would have silently executed the narrowing:
        // their question answered as a different question, with a confident page of results.
        let c = plan_returning(
            vec![act_with_relation(
                "hits",
                ActName::FindExact,
                Some(caller_ids(IdKind::Resource)),
                StageRelation::Seed,
            )],
            vec![ReturnSpec {
                stage: StageName::parse("hits").unwrap(),
                with: vec![],
            }],
        );
        let errs = validate(&c).unwrap_err();
        assert!(
            errs.iter()
                .any(|e| e.reason == RefusalReason::UnsupportedSeedKind),
            "got: {errs:?}"
        );
    }

    #[test]
    fn the_same_stage_with_the_relation_its_act_accepts_is_legal() {
        // The other half of the pair. Without it the test above would also pass if `find-exact`
        // refused every input for some unrelated reason, which would make it evidence of nothing.
        let mut c = plan(
            vec![act_with_relation(
                "hits",
                ActName::FindExact,
                Some(caller_ids(IdKind::Resource)),
                StageRelation::Bound,
            )],
            vec!["hits"],
        );
        set_intentions(&mut c, "composable fragments");
        assert!(validate(&c).is_ok(), "got: {:?}", validate(&c).err());
    }

    #[test]
    fn the_relation_is_read_from_the_edge_rather_than_from_a_sibling_of_the_input() {
        // `[amended — 2026-08-08]` This check used to read `matches!(inv.bounds_mode, Some(Seed))`
        // off the invocation, where the relation was an `Option` whose "required whenever `input`
        // is present" invariant lived only in prose. An input with no relation therefore fell
        // through to `false` and was checked against `accepts_bounds` — a silent narrowing, the
        // exact substitution the refusal above exists to prevent.
        //
        // That state is now unrepresentable rather than merely unreachable, which is why THIS test
        // can only assert the positive: both relations are read, from the edge, for both input
        // sources. The absent case is pinned where it now lives — as a deserialization failure, in
        // `stage::tests::an_input_with_no_declared_relation_does_not_deserialize`.
        let upstream_seed = act_with_relation(
            "near",
            ActName::FollowFrom,
            upstream("hits"),
            StageRelation::Seed,
        );
        let caller_bound = act_with_relation(
            "hits",
            ActName::FollowFrom,
            Some(caller_ids(IdKind::Resource)),
            StageRelation::Bound,
        );
        let StageNode::Act(up) = &upstream_seed else {
            unreachable!()
        };
        let StageNode::Act(ca) = &caller_bound else {
            unreachable!()
        };
        assert_eq!(
            up.inputs[0].relation(),
            StageRelation::Seed,
            "an upstream edge carries its own relation"
        );
        assert_eq!(
            ca.inputs[0].relation(),
            StageRelation::Bound,
            "so does a caller-supplied one"
        );

        // **The negative half needed a new subject** `[2026-08-14]`. It used to be this same
        // `follow-from` plan: the act accepted seeds and not bounds, so a `Bound` relation refused
        // as `UnsupportedBoundKind`. It now accepts BOTH — a resource seed to grow from and a
        // resource bound to stay within — so that plan is legal and the assertion would have had to
        // be deleted to go green.
        //
        // Re-pointed instead, at an act that genuinely does not take a resource bound: `survey`
        // accepts `[Cogmap, Context]`, which are served by the anchor pair. The rule under test is
        // the relation being READ, and it needs a case where reading it changes the answer.
        let survey_resource_bound = act_with_relation(
            "regions",
            ActName::Survey,
            Some(caller_ids(IdKind::Resource)),
            StageRelation::Bound,
        );
        assert!(
            validate(&plan(vec![survey_resource_bound], vec!["regions"]))
                .unwrap_err()
                .iter()
                .any(|e| e.reason == RefusalReason::UnsupportedBoundKind),
            "survey scopes to a cogmap or a context, never to a set of resources"
        );

        // And the plan that used to be refused is now WELL-FORMED as far as the relation goes —
        // asserted as the absence of that refusal, so this reads as a capability that opened rather
        // than as a check that was dropped.
        if let Err(errs) = validate(&plan(vec![caller_bound], vec!["hits"])) {
            assert!(
                !errs
                    .iter()
                    .any(|e| e.reason == RefusalReason::UnsupportedBoundKind),
                "follow-from now accepts a resource bound — it constrains the whole walk; \
                 got {errs:?}"
            );
        }
    }

    // ---- Hydration sections -----------------------------------------------------------------

    #[test]
    fn a_section_this_door_does_not_hydrate_is_refused_with_somewhere_to_go() {
        // `body` is a real word in the shared vocabulary, so it deserializes — and is refused
        // here, which is the point of not making it a narrow query-local enum. A refusal that only
        // said no would leave the caller guessing; this one names `show`.
        let mut c = plan_returning(
            vec![act(
                "hits",
                ActName::FindExact,
                Some(caller_ids(IdKind::Resource)),
            )],
            vec![ReturnSpec {
                stage: StageName::parse("hits").unwrap(),
                with: vec![ResourceSection::Body],
            }],
        );
        set_intentions(&mut c, "q");
        let errs = validate(&c).unwrap_err();
        let hit = errs
            .iter()
            .find(|e| e.reason == RefusalReason::SectionNotAvailable)
            .unwrap_or_else(|| panic!("got: {errs:?}"));
        assert_eq!(hit.stage.as_ref().unwrap().as_str(), "hits");
        assert!(hit.detail.contains("show"), "got: {}", hit.detail);
        assert!(
            hit.detail.contains("open-meta"),
            "a refusal must name what this door DOES offer; got: {}",
            hit.detail
        );
    }

    #[test]
    fn a_refused_section_comes_back_alongside_every_other_refusal_not_instead_of_them() {
        // THE reason this refusal lives at validation rather than at deserialization. Were `with`
        // a single-member enum, `body` would fail to parse and serde would short-circuit — this
        // caller would learn about their section and never hear about their dangling reference,
        // in a deserializer's vocabulary rather than this contract's.
        let mut c = plan_returning(
            vec![act("hits", ActName::FindExact, upstream("ghost"))],
            vec![ReturnSpec {
                stage: StageName::parse("hits").unwrap(),
                with: vec![ResourceSection::Body, ResourceSection::Edges],
            }],
        );
        set_intentions(&mut c, "q");
        let errs = validate(&c).unwrap_err();
        assert_eq!(
            errs.iter()
                .filter(|e| e.reason == RefusalReason::SectionNotAvailable)
                .count(),
            2,
            "both refused sections, not just the first; got: {errs:?}"
        );
        assert!(
            errs.iter().any(|e| e.detail.contains("undeclared stage")),
            "and the unrelated topology refusal survives alongside them; got: {errs:?}"
        );
    }

    #[test]
    fn the_section_this_door_does_hydrate_passes() {
        // The bite check for the pair above: if `ADMITTED_SECTIONS` were empty, or the containment
        // test were inverted, every one of these tests would still be green.
        let mut c = plan_returning(
            vec![act("wide", ActName::FindAboutAnywhere, None)],
            vec![ReturnSpec {
                stage: StageName::parse("wide").unwrap(),
                with: vec![ResourceSection::OpenMeta],
            }],
        );
        set_intentions(&mut c, "salience");
        assert!(validate(&c).is_ok(), "got: {:?}", validate(&c).err());
    }

    // ---- What validate PROMISES about the response ------------------------------------------

    #[test]
    fn the_outcome_names_the_currency_and_the_score_kind_of_each_returned_stage() {
        // The thing OpenAPI cannot state: `returned` is an open map whose keys are the caller's own
        // stage names and whose value shape depends on which act each stage runs.
        //
        // With the envelope tagging CURRENCY only, `produced` alone no longer separates two acts
        // that both return resources — which is exactly why the promise carries `score_kind` too.
        // Told "resources" plus "vec_norm", a caller can write their parser and stop thinking.
        let mut c = plan(
            vec![
                act("wide", ActName::FindAboutAnywhere, None),
                act("quoted", ActName::FindExact, None),
            ],
            vec!["wide", "quoted"],
        );
        set_intentions(&mut c, "composable fragments");
        let out = ValidationOutcome::of(&validate(&c).expect("plan is legal"));
        let wide = &out.will_return[&StageName::parse("wide").unwrap()];
        let quoted = &out.will_return[&StageName::parse("quoted").unwrap()];

        assert_eq!(wide.produced, ProducedVariant::Resources);
        assert_eq!(quoted.produced, ProducedVariant::Resources);
        assert_eq!(
            wide.produced, quoted.produced,
            "same currency, which the envelope now says and nothing more"
        );
        assert_eq!(wide.score_kind, Some(ScoreKind::VecNorm));
        assert_eq!(quoted.score_kind, Some(ScoreKind::FtsNorm));
        assert_ne!(
            wide.score_kind, quoted.score_kind,
            "and the quantity is what tells them apart"
        );
    }

    #[test]
    fn the_promised_score_kind_and_the_promised_range_name_the_same_quantity() {
        // Two facts about one quantity, and they must not drift: `score_kind` is what a ROW will
        // carry, `orders_by` is where its RANGE lives (which cannot sensibly ride per row). Both
        // derive from `orders_by.field`, and this is what holds them together — a caller reads the
        // kind off a hit and looks up its range on the stage, so a mismatch would send them to the
        // wrong scale.
        //
        // `[re-pointed — 2026-08-12]` The subject was `survey`, and the promise was read through
        // `ValidationOutcome`. The flip made that impossible rather than merely awkward: the
        // reachable set is now exactly the three find acts, every one of which produces Resources
        // on a UNIT-interval score, so **no plan `validate` accepts can carry a Regions variant or
        // a non-unit range through the outcome at all**. Split rather than weakened — the
        // derivation keeps its witness over a reachable act, and the region case is asserted one
        // layer down, against the same two accessors `ValidationOutcome::of` reads.
        let c = plan_with_intention(vec![act("hits", ActName::FindExact, None)], vec!["hits"]);
        let out = ValidationOutcome::of(&validate(&c).expect("legal"));
        let hits = &out.will_return[&StageName::parse("hits").unwrap()];

        assert_eq!(hits.produced, ProducedVariant::Resources);
        assert_eq!(
            hits.score_kind.as_ref().map(ScoreKind::as_str),
            hits.orders_by.as_ref().map(|q| q.field.as_str())
        );
        // And the range is carried rather than left to a convention about the name.
        assert!(matches!(
            hits.orders_by.as_ref().map(|q| &q.scale),
            Some(crate::types::query::QuantityScale::UnitInterval)
        ));

        // The region case, at the layer that survives the flip. `region_score` is NOT [0,1] and its
        // name does not say so, which is exactly why the pairing has to hold for THIS act — and
        // `survey` is the only act it can be asked about.
        //
        // `[amended — 2026-08-16]` Survey now produces RESOURCES (the ratified ⟨3⟩ redesign), not
        // regions. The `score_kind`/`orders_by`/`scale` pairing still holds — `region_score` is
        // still the quantity, still `OtherRange`, still named by both accessors. What changed is
        // `produced_variant`: it is now `Resources`, because survey returns resource rows. The
        // `Regions` variant of `ProducedVariant` is now unexercised by any declaration — kept
        // rather than deleted, because a future act that produces regions would need it.
        let survey = declaration(&ActName::Survey).expect("survey is declared");
        assert_eq!(
            survey.score_kind().as_ref().map(ScoreKind::as_str),
            survey.orders_by.as_ref().map(|q| q.field.as_str())
        );
        assert!(matches!(
            survey.orders_by.as_ref().map(|q| &q.scale),
            Some(crate::types::query::QuantityScale::OtherRange { .. })
        ));
        assert_eq!(survey.produced_variant(), Some(ProducedVariant::Resources));
    }

    #[test]
    fn the_outcome_carries_exactly_the_keys_returns_asked_for_no_more_no_fewer() {
        // A stage that only FEEDS a downstream one is never hydrated and must not appear here —
        // promising a key the response will not carry is the same class of lie as omitting one it
        // will.
        let mut c = plan(
            vec![
                act("seeds", ActName::FindAboutAnywhere, None),
                act("narrowed", ActName::FindAboutWithin, upstream("seeds")),
            ],
            vec!["narrowed"],
        );
        set_intentions(&mut c, "x");
        let out = ValidationOutcome::of(&validate(&c).expect("legal"));

        assert_eq!(out.will_return.len(), 1);
        assert!(out
            .will_return
            .contains_key(&StageName::parse("narrowed").unwrap()));
        assert!(
            !out.will_return
                .contains_key(&StageName::parse("seeds").unwrap()),
            "an intermediate stage is not returned, so it is not promised"
        );
        // But it IS in the run order — the trace covers every stage, and the order is the other
        // thing a DAG does not otherwise reveal.
        assert_eq!(
            out.order,
            vec![
                StageName::parse("seeds").unwrap(),
                StageName::parse("narrowed").unwrap()
            ]
        );
    }

    #[test]
    fn the_outcome_tells_a_caller_which_optional_fields_will_be_null() {
        // The reason `discloses` exists at all: a caller learns which optional fields will be
        // filled HERE rather than by finding a null in a response and guessing whether it means
        // "cannot" or "none".
        //
        // `find-exact` declares nothing, and the reason is not that it has nothing to say: a find
        // act is exactly the kind that COULD report where in a resource it matched, and
        // `registry.rs`'s `match_location_is_declared_by_no_act_until_the_wide_fragments_carry_the_
        // chunk_out` holds every act to declaring nothing until the executor fills it. So this is a
        // promise of an empty set, made deliberately.
        let c = plan_with_intention(
            vec![act(
                "hits",
                ActName::FindExact,
                Some(caller_ids(IdKind::Resource)),
            )],
            vec!["hits"],
        );
        let out = ValidationOutcome::of(&validate(&c).expect("legal"));
        let near = &out.will_return[&StageName::parse("hits").unwrap()];

        assert_eq!(near.produced, ProducedVariant::Resources);
        assert_eq!(near.score_kind, Some(ScoreKind::FtsNorm));
        assert!(
            near.discloses.is_empty(),
            "find-exact declares no disclosure; got: {:?}",
            near.discloses
        );
        // So a caller also knows `located_at` will be absent on every row, before asking.
        assert!(!near
            .discloses
            .contains(&crate::types::query::Disclosure::MatchLocation));
    }

    #[test]
    fn a_returned_combinator_is_refused_rather_than_silently_omitted_from_the_promise() {
        // `[re-pointed — 2026-08-09]` This asserted that a combinator was ABSENT from `will_return`
        // — "an honest 'I cannot tell you' instead of a fabricated variant" — and its own comment
        // noted that a combinator "cannot currently be a returned stage. Whoever makes it one has
        // to come here."
        //
        // The omission was not enough, and review found what it left open. Nothing refused the
        // plan: the compiler emitted a hit arm for the combinator, and the assembler dropped every
        // row for want of a score kind — answering `disposition: answered` with an empty list
        // beside a tally saying rows existed. A promise that silently omits a key is not a
        // constraint; it is a gap the layers below walk straight through.
        //
        // The limitation is now enforced where it is decidable. A combinator's rows come from two
        // or more acts, so the stage has no single `orders_by` and no single `score_kind`, and
        // hydrating it would put two acts' rows into ONE ordered list — the merged list
        // `no-cross-act-ranking` exists to make unrepresentable. Combining stays legal; asking for
        // the combined rows back does not.
        let c = plan_with_intention(
            vec![
                act("a", ActName::FindExact, Some(caller_ids(IdKind::Resource))),
                act("b", ActName::FindExact, Some(caller_ids(IdKind::Resource))),
                StageNode::Combine(CombineNode {
                    name: StageName::parse("merged").unwrap(),
                    op: CombineOp::Union,
                    inputs: vec![
                        StageName::parse("a").unwrap(),
                        StageName::parse("b").unwrap(),
                    ],
                }),
            ],
            vec!["merged"],
        );
        let errs = validate(&c).expect_err("a combinator may not be returned");
        assert!(
            errs.iter()
                .any(|e| e.reason == RefusalReason::StageNotReturnable
                    && e.stage.as_ref().is_some_and(|s| s.as_str() == "merged")),
            "got: {errs:?}"
        );
    }

    /// `A − B` — the shape the op exists for, and the only arity it admits.
    fn difference(name: &str, minuend: &str, subtrahend: &str) -> StageNode {
        StageNode::Combine(CombineNode {
            name: StageName::parse(name).unwrap(),
            op: CombineOp::Difference,
            inputs: vec![
                StageName::parse(minuend).unwrap(),
                StageName::parse(subtrahend).unwrap(),
            ],
        })
    }

    #[test]
    fn a_two_input_difference_is_admitted() {
        // The boundary the refusal below is measured against. Without this, an arity rule that
        // refused EVERY difference would look identical from the failing side.
        let c = plan_with_intention(
            vec![
                act("a", ActName::FindExact, Some(caller_ids(IdKind::Resource))),
                act("b", ActName::FindExact, Some(caller_ids(IdKind::Resource))),
                difference("gap", "a", "b"),
            ],
            vec!["a"],
        );
        assert!(validate(&c).is_ok(), "got: {:?}", validate(&c).unwrap_err());
    }

    #[test]
    fn a_three_input_difference_is_refused_because_the_union_it_folds_would_have_no_stage() {
        // Postgres would evaluate `a EXCEPT b EXCEPT c` as `a − (b ∪ c)` — the exact question this
        // op exists for, one stage cheaper. It is refused anyway: the fold gives `b ∪ c` no stage,
        // so nothing tallies it and no reader can see how large the set that did the subtracting
        // was. Declaring the union as its own stage is what makes the narrowing legible.
        //
        // Asserted as a REFUSAL rather than a truncation: silently dropping the third input would
        // answer a narrower question than the one asked.
        let c = plan_with_intention(
            vec![
                act("a", ActName::FindExact, Some(caller_ids(IdKind::Resource))),
                act("b", ActName::FindExact, Some(caller_ids(IdKind::Resource))),
                act("c", ActName::FindExact, Some(caller_ids(IdKind::Resource))),
                StageNode::Combine(CombineNode {
                    name: StageName::parse("gap").unwrap(),
                    op: CombineOp::Difference,
                    inputs: vec![
                        StageName::parse("a").unwrap(),
                        StageName::parse("b").unwrap(),
                        StageName::parse("c").unwrap(),
                    ],
                }),
            ],
            vec!["a"],
        );
        let errs = validate(&c).expect_err("a difference takes exactly two inputs");
        let hit = errs
            .iter()
            .find(|e| {
                e.reason == RefusalReason::CombinatorArity
                    && e.stage.as_ref().is_some_and(|s| s.as_str() == "gap")
            })
            .unwrap_or_else(|| panic!("got: {errs:?}"));
        // The refusal has to name the repair, not just the rule — the caller's question IS
        // expressible and the union stage is the whole of what they are missing.
        assert!(
            hit.detail.contains("union"),
            "a refusal that does not name the route is a dead end: {}",
            hit.detail
        );
    }

    #[test]
    fn a_difference_produces_its_minuends_kind_and_never_its_subtrahends() {
        // `produced_kind_of` walks a combinator to `inputs.first()`. For a union or an intersect
        // that is arbitrary-but-consistent — mixed kinds are a malformed plan either way. For a
        // difference it is LOAD-BEARING: the stage produces a subset of its minuend, so consulting
        // the subtrahend would attribute the wrong kind to a perfectly well-formed plan.
        //
        // `[amended — 2026-08-16]` The two arms used to differ in kind (survey produced `Region`,
        // find-exact produced `Resource`), which was what made the assertion bite — flip
        // `produced_kind_of` to `.last()` and `UnsupportedSeedKind` would appear. Survey now
        // produces `Resource` (the ratified ⟨3⟩ redesign), so both arms are `Resource` and the
        // difference is resource−resource. The test validates clean rather than asserting the
        // ABSENCE of a seed-kind refusal. The `produced_kind_of` invariant is still witnessed by
        // this plan: `FollowFrom` accepts `Resource` seeds, the difference produces `Resource`
        // (the minuend's kind), and `validate` accepts it.
        let c = plan_with_intention(
            vec![
                act(
                    "tasks",
                    ActName::FindExact,
                    Some(caller_ids(IdKind::Resource)),
                ),
                act("regions", ActName::Survey, Some(caller_ids(IdKind::Cogmap))),
                difference("gap", "tasks", "regions"),
                act(
                    "reached",
                    ActName::FollowFrom,
                    Some(StageInput::Upstream {
                        relation: StageRelation::Seed,
                        stage: StageName::parse("gap").unwrap(),
                    }),
                ),
            ],
            vec!["reached"],
        );
        validate(&c).expect("the plan validates — both arms produce resources, the difference is resource−resource, and FollowFrom accepts resource seeds");
    }

    /// **The question this op was added for, written out and validated end to end.**
    ///
    /// *"Which tasks advancing this goal declare neither `open_meta.witnesses` nor
    /// `open_meta.enables`"* — `A − (B ∪ C)`, the shape
    /// [Dogfood: register coverage is a composition](./01a0002b-9fd1-78c3-b1e4-7e3400e9b5d0) names.
    ///
    /// It is here rather than in an execute test because what it witnesses is EXPRESSIBILITY, and
    /// that is decidable without a corpus: every refusal in this contract but one is static, so a
    /// plan that validates is a plan the compiler will emit.
    ///
    /// # The shape below is the SECOND one, and the first was expressible and answered nothing
    ///
    /// `[falsified against prod — 2026-08-15]` This test first bounded the WALK by the difference —
    /// `follow-from(seed = the goal, bound = gap)` — on the reasoning that
    /// [`crate::types::query::registry`]'s note says the bound is *"applied where visibility is
    /// applied so it constrains INTERMEDIATE nodes and not merely the returned set"*, which also
    /// absorbs the act's fixed depth of 2.
    ///
    /// **That plan validates, compiles, runs, and returns zero rows for a structural reason.**
    /// `__temper_ungated_follow_from` seeds only from ids that survive the bound —
    /// `FROM unnest(p_seed_ids) AS s(id) WHERE EXISTS (SELECT 1 FROM admitted a WHERE a.id = s.id)`,
    /// where `admitted` is `visible ∩ p_bound_ids`. The seed here is a **goal**; the bound is a set
    /// of **tasks**; a goal is never in it, so the walk never starts. The doc note is true and was
    /// over-read: the bound constrains intermediate nodes *and the seed*.
    ///
    /// **Nothing in this crate could have caught it**, and that is the lesson rather than the bug.
    /// `validate` is static — it answers *"is this expressible"*, and the wrong plan is perfectly
    /// expressible. Only running it against a corpus distinguishes the two, which is exactly the
    /// gap between this test and the task's own third acceptance criterion.
    ///
    /// So the walk runs UNBOUNDED and the narrowing happens in set operations after it — which is
    /// the shape the task originally proposed, and it was right. The act's fixed depth of 2 is
    /// absorbed by `∩ tasks`: measured on prod `[2026-08-15]`, hop 2 adds exactly one node and no
    /// additional task.
    ///
    /// # What this still catches that `a_two_input_difference_is_admitted` cannot
    ///
    /// **The difference cannot be the returned stage.** A combinator's rows have no single act to
    /// score them (`StageNotReturnable`), so the answer's stage cannot be asked for directly — the
    /// composition returns the walk, and `gap`'s size is read from its trace.
    ///
    /// `[amended — 2026-08-15]` This read *"[`crate::types::query::trace::StageTrace`] carries no
    /// produced count, so a terminal combinator's row count is otherwise recoverable only from a
    /// downstream stage's `input_ids`, and `gap` has no downstream. Its `narrowed_by` disclosure is
    /// what makes the answer readable at all."* **The first clause is now false**:
    /// [`crate::types::query::trace::StageTrace::produced_ids`] carries it for every stage, which
    /// is what that sentence was evidence for the absence of.
    ///
    /// What survives is the part that was never about the count. `narrowed_by` on a difference
    /// names **which arm was the subtrahend** — a combinator contributes no per-input entries, so
    /// `a − b` and `b − a` are otherwise the same trace — and reports `excluded` as
    /// `|minuend| − |result|` rather than `|subtrahend|`, an arithmetic a reader holding three raw
    /// counts can get wrong in the flattering direction. So the two disclosures are not redundant:
    /// this one answers *how many*, that one answers *what narrowed what*.
    #[test]
    fn the_register_coverage_question_is_expressible_as_a_composition() {
        let selection = |name: &str, filter: ResourceFilter| {
            StageNode::Act(ActInvocation {
                order: None,
                name: StageName::parse(name).unwrap(),
                act: ActName::FindResourcesWith,
                intention: None,
                inputs: vec![],
                terms: BTreeMap::new(),
                resource_filter: Some(filter),
                edge_filter: None,
                properties: vec![],
                artifact_filter: vec![],
            })
        };
        let has_key = |key: &str| ResourceFilter {
            properties: vec![PropertyPredicate {
                key: key.to_string(),
                op: PropertyOp::HasKey,
            }],
            ..Default::default()
        };
        let combine = |name: &str, op: CombineOp, a: &str, b: &str| {
            StageNode::Combine(CombineNode {
                name: StageName::parse(name).unwrap(),
                op,
                inputs: vec![StageName::parse(a).unwrap(), StageName::parse(b).unwrap()],
            })
        };

        let compose = |returned: &str| Composition {
            outcome: OutcomeDeclaration {
                returns: vec![ReturnSpec {
                    stage: StageName::parse(returned).unwrap(),
                    with: vec![],
                }],
            },
            stages: vec![
                // UNBOUNDED, per the falsification above: a bounded walk whose seed is outside the
                // bound never starts.
                StageNode::Act(ActInvocation {
                    order: None,
                    name: StageName::parse("advancing").unwrap(),
                    act: ActName::FollowFrom,
                    intention: None,
                    inputs: vec![StageInput::Caller {
                        relation: StageRelation::Seed,
                        ids: IdSet {
                            kind: IdKind::Resource,
                            provenance: None,
                            ids: vec![uuid::Uuid::now_v7()],
                        },
                    }],
                    terms: BTreeMap::new(),
                    resource_filter: None,
                    edge_filter: Some(EdgeFilter {
                        labels: vec!["advances".to_string()],
                        ..Default::default()
                    }),
                    properties: vec![],
                    artifact_filter: vec![],
                }),
                selection(
                    "tasks",
                    ResourceFilter {
                        doc_type: vec!["task".to_string()],
                        ..Default::default()
                    },
                ),
                // Absorbs both the non-task advancers (4 of 35, measured) and the depth-2 arrivals.
                combine(
                    "advancing_tasks",
                    CombineOp::Intersect,
                    "advancing",
                    "tasks",
                ),
                selection("witnessing", has_key("witnesses")),
                selection("enabling", has_key("enables")),
                combine("declared", CombineOp::Union, "witnessing", "enabling"),
                combine("gap", CombineOp::Difference, "advancing_tasks", "declared"),
            ],
        };

        validate(&compose("advancing"))
            .unwrap_or_else(|e| panic!("the question must be expressible; got {e:?}"));

        // **The denominator.** Without this, the assertion above is "some composition validates",
        // which a plan with the difference stage deleted would satisfy just as well. The SAME plan
        // asking for the answer's rows back is refused — which is why the count has to be read from
        // the trace, and why the subtraction disclosure exists.
        let errs = validate(&compose("gap")).expect_err("a combinator's rows have no scorer");
        assert!(
            errs.iter()
                .any(|e| e.reason == RefusalReason::StageNotReturnable
                    && e.stage.as_ref().is_some_and(|s| s.as_str() == "gap")),
            "got: {errs:?}"
        );
    }

    #[test]
    fn a_three_input_union_stays_legal_so_the_arity_rule_is_per_op() {
        // The other half: the ceiling belongs to `difference` alone. A rule written on
        // `CombineNode` rather than on the op would take the three-way union with it, and nothing
        // else in the contract would have said so.
        let c = plan_with_intention(
            vec![
                act("a", ActName::FindExact, Some(caller_ids(IdKind::Resource))),
                act("b", ActName::FindExact, Some(caller_ids(IdKind::Resource))),
                act("c", ActName::FindExact, Some(caller_ids(IdKind::Resource))),
                StageNode::Combine(CombineNode {
                    name: StageName::parse("merged").unwrap(),
                    op: CombineOp::Union,
                    inputs: vec![
                        StageName::parse("a").unwrap(),
                        StageName::parse("b").unwrap(),
                        StageName::parse("c").unwrap(),
                    ],
                }),
            ],
            vec!["a"],
        );
        assert!(validate(&c).is_ok(), "got: {:?}", validate(&c).unwrap_err());
    }

    #[test]
    fn a_combinator_that_is_not_returned_stays_legal() {
        // The boundary: combining is the point of having combinators. Only asking for the combined
        // rows BACK is refused, and a composition that unions two stages and returns one of them is
        // exactly the shape the DAG exists for.
        let c = plan_with_intention(
            vec![
                act("a", ActName::FindExact, Some(caller_ids(IdKind::Resource))),
                act("b", ActName::FindExact, Some(caller_ids(IdKind::Resource))),
                StageNode::Combine(CombineNode {
                    name: StageName::parse("merged").unwrap(),
                    op: CombineOp::Union,
                    inputs: vec![
                        StageName::parse("a").unwrap(),
                        StageName::parse("b").unwrap(),
                    ],
                }),
            ],
            vec!["a"],
        );
        assert!(validate(&c).is_ok(), "got: {:?}", validate(&c).unwrap_err());
    }

    #[test]
    fn the_promised_variant_is_the_one_a_real_output_reports() {
        // The two halves meeting: `ActDeclaration::produced_variant` PREDICTS from a declaration,
        // `StageOutput::variant` REPORTS from an actual output. Separate enums, or one hand-kept
        // table, could disagree — and a caller who parsed against the promise would break on the
        // response.
        use crate::types::query::stage::StageOutput;
        for (variant, actual) in [
            (
                ProducedVariant::Resources,
                StageOutput::Resources { hits: vec![] },
            ),
            (
                ProducedVariant::Regions,
                StageOutput::Regions { hits: vec![] },
            ),
        ] {
            assert_eq!(variant, actual.variant());
        }
    }

    // `the_two_placeholder_fused_acts_are_not_refused_by_reading_their_host` stood here and is
    // DELETED rather than re-pointed, because the flip did not move its subject — it falsified it.
    // The test asserted that `survey` and `follow-from` validate clean, on the argument that the two
    // `Fused` declarations were among the reachable ones and so a rule keyed on that discriminant
    // would refuse the wrong acts. Both acts are now refused, deliberately, and
    // `an_act_whose_fragment_takes_arguments_no_slot_supplies_refuses_statically` asserts exactly
    // that over exactly them.
    //
    // What the deleted test also carried — that reachability is keyed on served-by names and never
    // on `build_state` — is NOT retired with it, but it now has one witness rather than two:
    // `a_served_act_this_builder_has_no_fragment_for_refuses_honestly`, where `substantiate` is
    // `Served` and unreachable. There is no `Fused`-and-reachable act left to witness the other
    // direction, and CALLABLE_FRAGMENTS' doc comment says so rather than implying both.

    // ---- The shape/capability seam ----------------------------------------------------------

    #[test]
    fn the_shape_pass_answers_without_consulting_any_declaration() {
        // A plan whose ONLY problem is that its act is not reachable from this surface. The
        // capability pass refuses it; the shape pass must not, because a client one release behind
        // would then decline a plan the server would run.
        //
        // `substantiate` is the subject rather than `survey`: it is `Served` by
        // `resource_standing_shape`, which is absent from `CALLABLE_FRAGMENTS`, and its
        // `accepts_*` lists are all empty — so a minimal plan over it raises exactly one refusal,
        // and that refusal is `NotSeparablyReachable`.
        let c = a_legal_single_stage_plan_over(ActName::Substantiate);

        let shape = validate_shape(&c);
        assert!(
            shape.is_empty(),
            "the shape pass raised {shape:?} for a well-formed plan; only expressibility belongs here"
        );

        let full = validate(&c).expect_err("the capability pass refuses an unreachable mechanic");
        assert!(
            full.iter()
                .any(|e| e.reason == RefusalReason::NotSeparablyReachable),
            "expected the capability pass to supply the refusal the shape pass withheld; got {full:?}"
        );
    }

    #[test]
    fn an_unknown_act_name_is_refused_from_the_type_rather_than_from_the_registry() {
        // `ActName` is open (its `#[serde(untagged)] Other` variant), so `"act": "made-up"`
        // deserializes into `Other` instead of failing serde — this is a caller-reachable refusal,
        // and it is answerable without the registry, which is what lets it sit in the shape pass.
        //
        // Pinned because the check was REWRITTEN when the passes split: it used to be
        // `declaration(&inv.act)` returning `None`, and it is now `matches!(inv.act,
        // ActName::Other(_))`. The two agree only because `search_family()` declares every
        // non-`Other` variant, so the equivalence is load-bearing and had no witness at all.
        let c = a_legal_single_stage_plan_over(ActName::Other("made-up".to_string()));

        let shape = validate_shape(&c);
        assert_eq!(shape.len(), 1, "got: {shape:?}");
        assert_eq!(shape[0].reason, RefusalReason::UnknownAct);
        assert_eq!(shape[0].stage.as_ref().map(|s| s.as_str()), Some("s"));

        // And the capability pass adds nothing: an act with no declaration is nothing it can
        // speak about, so the caller gets the one refusal that means something.
        let errs = validate(&c).expect_err("an act nobody declares is not a plan");
        assert_eq!(errs, shape, "got: {errs:?}");
    }

    #[test]
    fn a_cyclic_plan_still_hears_about_a_section_this_door_does_not_hydrate() {
        // The `returns` check reads no stage graph — it compares `with` against a constant — so
        // a cycle takes nothing away from its answer, and swallowing it would hand this caller
        // one of their two problems. `validate` returns EVERY refusal.
        //
        // Beside `a_refused_section_comes_back_alongside_every_other_refusal_not_instead_of_them`
        // rather than replacing it: that one's subject is a dangling reference, whose graph still
        // topologically sorts, so it cannot see this gate at all.
        let c = plan_returning(
            vec![
                act("a", ActName::FindExact, upstream("b")),
                act("b", ActName::FindExact, upstream("a")),
            ],
            vec![ReturnSpec {
                stage: StageName::parse("a").unwrap(),
                with: vec![ResourceSection::Body],
            }],
        );
        let errs = validate(&c).unwrap_err();
        assert!(
            errs.iter().any(|e| e.detail.contains("cycle")),
            "got: {errs:?}"
        );
        assert!(
            errs.iter()
                .any(|e| e.reason == RefusalReason::SectionNotAvailable),
            "a cycle must not swallow a refusal that never asked about the graph; got: {errs:?}"
        );
    }

    #[test]
    fn the_shape_pass_still_refuses_a_malformed_plan() {
        // The other direction: a shape refusal must not have migrated into the capability pass,
        // where `--check` would never see it.
        let mut c = a_legal_single_stage_plan_over(ActName::Substantiate);
        c.outcome.returns.clear();

        let shape = validate_shape(&c);
        assert!(
            shape
                .iter()
                .any(|e| e.reason == RefusalReason::NoReturns),
            "a composition that answers nothing is malformed regardless of what is built; got {shape:?}"
        );
    }

    // ---- Artifact asks on the composable arm ------------------------------------------------

    use crate::types::artifact_ask::walk::{paths_reached, VOCABULARIES_ENUMERATED, WALKS_BUILT};
    use crate::types::artifact_ask::{
        ArtifactAsk, ArtifactPredicate, LoadedShape, ShapeHome, ShapeLoad, ShapeSuccessor,
        ARTIFACT_INTENTS, ASKABLE_SHAPE_STATES,
    };
    use crate::types::ids::ShapeId;
    use serde_json::{json, Value};
    use std::cell::Cell;
    use std::collections::BTreeSet;
    use std::thread::LocalKey;

    fn sid(id: u128) -> ShapeId {
        ShapeId::from(Uuid::from_u128(id))
    }

    /// The home every shape below lives in unless a test says otherwise.
    fn home() -> ShapeHome {
        ShapeHome {
            anchor_table: "kb_contexts".to_string(),
            anchor_id: Uuid::from_u128(100),
        }
    }

    fn shape_at(id: u128, home: &ShapeHome, schema: Value) -> LoadedShape {
        LoadedShape {
            shape_id: sid(id),
            shape_version: 1,
            home_anchor_table: home.anchor_table.clone(),
            home_anchor_id: home.anchor_id,
            kind_owner_table: "kb_teams".to_string(),
            kind_owner_id: Uuid::from_u128(200),
            artifact_kind: "measurement".to_string(),
            schema,
        }
    }

    /// A shape in [`home`] declaring `unit`, a string, and `count`, an integer.
    fn measurement(id: u128) -> LoadedShape {
        shape_at(
            id,
            &home(),
            json!({ "properties": {
                "unit": { "type": "string" },
                "count": { "type": "integer" }
            } }),
        )
    }

    fn loaded(shapes: Vec<LoadedShape>) -> ShapeContext {
        shapes
            .into_iter()
            .map(|s| (s.shape_id, ShapeLoad::Loaded(s)))
            .collect()
    }

    /// An ask of shape `id` that `path` is present.
    fn asking(id: u128, path: &str) -> ArtifactAsk {
        ArtifactAsk {
            shape: sid(id),
            predicates: vec![ArtifactPredicate {
                path: vec![path.to_string()],
                op: PropertyOp::HasKey,
            }],
            intent: vec![],
            include_folded: false,
            shape_states: vec![],
        }
    }

    /// A `find-resources-with` stage carrying `asks`, bounded by `input` when there is one.
    fn selecting(name: &str, asks: Vec<ArtifactAsk>, input: Option<StageInput>) -> StageNode {
        match act(name, ActName::FindResourcesWith, input) {
            StageNode::Act(mut inv) => {
                inv.artifact_filter = asks;
                StageNode::Act(inv)
            }
            other => other,
        }
    }

    /// A caller-supplied anchor naming `home`.
    fn anchored_to(home: &ShapeHome) -> Option<StageInput> {
        let kind = if home.anchor_table == "kb_cogmaps" {
            IdKind::Cogmap
        } else {
            IdKind::Context
        };
        Some(StageInput::Caller {
            relation: StageRelation::Bound,
            ids: IdSet {
                kind,
                provenance: None,
                ids: vec![home.anchor_id],
            },
        })
    }

    /// `stages`, then a `find-exact` stage bounded by the first of them and returned — a selection
    /// orders nothing and is not returnable itself.
    fn answered_by_find(stages: Vec<StageNode>) -> Composition {
        let first = stages[0].name().as_str().to_string();
        let mut all = stages;
        all.push(act("hits", ActName::FindExact, upstream(&first)));
        plan(all, vec!["hits"])
    }

    fn stage(name: &str) -> StageName {
        StageName::parse(name).unwrap()
    }

    fn reasons_of(rs: &[PlanRefusal]) -> Vec<RefusalReason> {
        rs.iter().map(|r| r.reason.clone()).collect()
    }

    /// How far a thread-local counter moved while `run` ran.
    fn counted<T>(counter: &'static LocalKey<Cell<usize>>, run: impl FnOnce() -> T) -> (usize, T) {
        let before = counter.with(Cell::get);
        let out = run();
        (counter.with(Cell::get) - before, out)
    }

    // ── The slot, and which acts admit it ───────────────────────────────────────────────────

    /// Every act but the two selection-shaped acts refuses a non-empty `artifact_filter` with
    /// `filter_not_applicable` and the redirect a resource narrowing gets on those acts. Bites the
    /// capability check: without it, nothing on these plans names the slot. The redirect names
    /// both acts — the one that selects and the one that returns rows.
    #[test]
    fn every_act_but_the_two_selection_shaped_acts_refuses_an_artifact_filter() {
        let shapes = loaded(vec![measurement(1)]);
        for a in [
            ActName::FindExact,
            ActName::FindAboutAnywhere,
            ActName::FindAboutWithin,
            ActName::Survey,
            ActName::FollowFrom,
        ] {
            let names_the_slot = |rs: &[PlanRefusal]| {
                rs.iter()
                    .filter(|r| {
                        r.reason == RefusalReason::FilterNotApplicable
                            && r.stage.as_ref() == Some(&stage("s"))
                            && r.detail.contains("`artifact_filter`")
                            && r.detail.contains("find-resources-with")
                            && r.detail.contains("list-resources-with")
                    })
                    .count()
            };
            let bare = a_legal_single_stage_plan_over(a.clone());
            let without =
                super::validate(&bare, &mut shapes.session()).map_or_else(|rs| rs, |_| vec![]);
            assert_eq!(names_the_slot(&without), 0, "{a:?} without the slot");

            let mut asked = bare.clone();
            if let StageNode::Act(inv) = &mut asked.stages[0] {
                inv.artifact_filter = vec![asking(1, "unit"), asking(1, "count")];
            }
            let rs = super::validate(&asked, &mut shapes.session())
                .expect_err("only find-resources-with admits the slot");
            assert_eq!(
                names_the_slot(&rs),
                1,
                "{a:?}: one refusal for the slot, however many asks it carries: {rs:?}"
            );
        }
    }

    /// The two acts admitting two slots: a resource filter and an artifact filter on one
    /// selection-shaped stage are admitted together, and the ask is sealed. The selection is
    /// piped into a find act; the list stage is returned itself.
    #[test]
    fn both_selection_shaped_acts_admit_a_resource_filter_and_an_artifact_filter_together() {
        let shapes = loaded(vec![measurement(1)]);
        for a in [ActName::FindResourcesWith, ActName::ListResourcesWith] {
            let mut sel = match act("sel", a.clone(), None) {
                StageNode::Act(mut inv) => {
                    inv.artifact_filter = vec![asking(1, "unit")];
                    StageNode::Act(inv)
                }
                other => other,
            };
            if let StageNode::Act(inv) = &mut sel {
                inv.resource_filter = Some(ResourceFilter {
                    doc_type: vec!["task".to_string()],
                    ..Default::default()
                });
            }
            let c = if a == ActName::ListResourcesWith {
                plan(vec![sel], vec!["sel"])
            } else {
                answered_by_find(vec![sel])
            };
            let v = super::validate(&c, &mut shapes.session())
                .unwrap_or_else(|rs| panic!("{a:?}: both slots narrow one stage: {rs:?}"));
            assert_eq!(v.asks(&stage("sel")).len(), 1, "{a:?}");
        }
    }

    /// An edge filter beside either resource slot is still refused: on the selection because it
    /// walks no edge, and the walk refuses the artifact slot.
    #[test]
    fn an_edge_filter_beside_either_resource_slot_is_still_refused() {
        let shapes = loaded(vec![measurement(1)]);
        let edges = EdgeFilter {
            labels: vec!["cites".to_string()],
            ..Default::default()
        };

        let mut sel = selecting("sel", vec![asking(1, "unit")], None);
        if let StageNode::Act(inv) = &mut sel {
            inv.edge_filter = Some(edges.clone());
        }
        let rs = super::validate(&answered_by_find(vec![sel]), &mut shapes.session())
            .expect_err("a selection walks no edge");
        assert!(
            rs.iter()
                .any(|r| r.reason == RefusalReason::FilterNotApplicable
                    && r.stage.as_ref() == Some(&stage("sel"))
                    && r.detail.contains("traverse edges")),
            "{rs:?}"
        );

        let mut walk = act(
            "walk",
            ActName::FollowFrom,
            caller_ids(IdKind::Resource).into(),
        );
        if let StageNode::Act(inv) = &mut walk {
            inv.edge_filter = Some(edges);
            inv.artifact_filter = vec![asking(1, "unit")];
        }
        let rs = super::validate(&plan(vec![walk], vec!["walk"]), &mut shapes.session())
            .expect_err("a walk admits no artifact filter");
        assert!(
            rs.iter()
                .any(|r| r.reason == RefusalReason::FilterNotApplicable
                    && r.stage.as_ref() == Some(&stage("walk"))
                    && r.detail.contains("`artifact_filter`")),
            "{rs:?}"
        );
    }

    /// A selection carrying asks is still not returnable — `StageNotReturnable` refuses it by act
    /// name, inherited rather than restated for asks — and what it produces for a downstream stage
    /// is resource ids, never artifacts. Bites an artifact-specific exemption from the returns rule,
    /// or a declaration whose output kind moved with the new slot.
    #[test]
    fn a_selection_that_asks_is_still_unreturnable_and_produces_resource_ids() {
        let shapes = loaded(vec![measurement(1)]);
        let c = plan(
            vec![selecting("sel", vec![asking(1, "unit")], None)],
            vec!["sel"],
        );
        let rs = super::validate(&c, &mut shapes.session())
            .expect_err("a selection orders nothing, so returning its rows is refused");
        assert!(
            rs.iter()
                .any(|r| r.reason == RefusalReason::StageNotReturnable
                    && r.stage == Some(stage("sel"))),
            "{rs:?}"
        );
        assert_eq!(
            declaration(&ActName::FindResourcesWith).and_then(|d| d.produces),
            Some(IdKind::Resource)
        );
    }

    // ── Validated through the session, sealed by stage and position ─────────────────────────

    /// A composition with no asks reads nothing from the session: it validates as it does against
    /// an empty context, and no shape is walked however large a shape the context holds.
    #[test]
    fn a_composition_with_no_asks_validates_alike_whatever_the_context() {
        let c = plan_with_intention(vec![act("s", ActName::FindExact, None)], vec!["s"]);
        let shapes = loaded(vec![two_paths(1)]);
        let (built, with) = counted(&WALKS_BUILT, || {
            super::validate(&c, &mut shapes.session()).map(|v| ValidationOutcome::of(&v))
        });
        assert_eq!(built, 0);
        assert_eq!(with, validate(&c).map(|v| ValidationOutcome::of(&v)));
    }

    /// Each stage's asks are sealed in filter order, in their validated form, and readable by
    /// stage and position. Bites a seal that drops them: every stage then reads empty.
    #[test]
    fn the_seal_holds_each_stages_validated_asks_by_position() {
        let shapes = loaded(vec![measurement(1), measurement(2)]);
        let c = answered_by_find(vec![
            selecting("a", vec![asking(1, "unit"), asking(2, "count")], None),
            selecting("b", vec![asking(2, "unit")], None),
        ]);
        let v =
            super::validate(&c, &mut shapes.session()).expect("every ask lies inside its shape");
        let shapes_of = |s: &str| {
            v.asks(&stage(s))
                .iter()
                .map(|a| a.shape().shape_id)
                .collect::<Vec<_>>()
        };
        assert_eq!(shapes_of("a"), vec![sid(1), sid(2)]);
        assert_eq!(shapes_of("b"), vec![sid(2)]);
        assert!(shapes_of("hits").is_empty(), "a stage that asks nothing");
        assert!(shapes_of("absent").is_empty(), "a name no stage carries");
        let first = &v.asks(&stage("a"))[0];
        assert_eq!(
            first.intent(),
            &["current", "member"],
            "the defaults applied"
        );
        assert_eq!(first.predicates()[0].path, vec!["unit".to_string()]);
    }

    /// An ask refused against its shape is refused at the stage carrying it, teaching as it does
    /// alone.
    #[test]
    fn an_ask_refused_by_its_shape_is_refused_at_its_stage() {
        let shapes = loaded(vec![measurement(1)]);
        let c = answered_by_find(vec![selecting("a", vec![asking(1, "units")], None)]);
        let rs = super::validate(&c, &mut shapes.session()).expect_err("`units` is not declared");
        assert_eq!(reasons_of(&rs), vec![RefusalReason::PathOutsideShape]);
        assert_eq!(rs[0].stage, Some(stage("a")));
        assert!(rs[0].teaches.is_some(), "the vocabulary rides the refusal");
    }

    /// The loader's five outcomes, through a composition: a loaded shape is admitted, and each of
    /// the other four is that arm's own refusal, at the stage, and the only one — so a composition
    /// whose one fault is an unaskable shape is refused by `validate`, before anything runs. A
    /// shape the context was not given answers what `NotAskable` does.
    #[test]
    fn each_loader_outcome_is_admitted_or_refused_as_its_arm_says() {
        let c = answered_by_find(vec![selecting("a", vec![asking(1, "unit")], None)]);
        for load in [
            ShapeLoad::Loaded(measurement(1)),
            ShapeLoad::NotAskable,
            ShapeLoad::Superseded {
                successor: Some(ShapeSuccessor {
                    shape_id: sid(9),
                    shape_version: 2,
                }),
            },
            ShapeLoad::Uncompilable { refused: None },
            ShapeLoad::SchemaTooLarge,
        ] {
            let expected = load.loaded().err();
            let shapes: ShapeContext = [(sid(1), load)].into_iter().collect();
            let got = super::validate(&c, &mut shapes.session());
            match expected {
                None => assert!(got.is_ok(), "{:?}", got.err()),
                Some(mut refusal) => {
                    refusal.stage = Some(stage("a"));
                    assert_eq!(got.err(), Some(vec![refusal]));
                }
            }
        }
        let absent = super::validate(&c, &mut ShapeContext::empty().session()).unwrap_err();
        let mut not_askable = ShapeLoad::NotAskable.loaded().unwrap_err();
        not_askable.stage = Some(stage("a"));
        assert_eq!(absent, vec![not_askable]);
    }

    // ── One home per stage ───────────────────────────────────────────────────────────────────

    /// A stage anchored to a home that is not its shape's is refused `ask_scope_conflict`,
    /// teaching the shape's home — a cogmap with the context's id is another home. Anchored to the
    /// shape's home, or not anchored at all, it is admitted. Bites the anchor arm.
    #[test]
    fn a_stage_anchored_away_from_its_shapes_home_is_a_scope_conflict() {
        let shapes = loaded(vec![measurement(1)]);
        let at = |anchor: Option<StageInput>| {
            super::validate(
                &answered_by_find(vec![selecting("a", vec![asking(1, "unit")], anchor)]),
                &mut shapes.session(),
            )
        };
        let elsewhere = ShapeHome {
            anchor_table: "kb_contexts".to_string(),
            anchor_id: Uuid::from_u128(101),
        };
        let a_cogmap_with_the_same_id = ShapeHome {
            anchor_table: "kb_cogmaps".to_string(),
            anchor_id: home().anchor_id,
        };
        for anchor in [elsewhere, a_cogmap_with_the_same_id] {
            let rs = at(anchored_to(&anchor)).expect_err("no resource can satisfy it");
            assert_eq!(reasons_of(&rs), vec![RefusalReason::AskScopeConflict]);
            assert_eq!(rs[0].stage, Some(stage("a")));
            assert_eq!(
                rs[0].teaches.as_ref().map(|t| t.homes.clone()),
                Some(vec![home()]),
                "it teaches the shape's home, never the caller's anchor"
            );
        }
        assert!(at(anchored_to(&home())).is_ok());
        assert!(
            at(None).is_ok(),
            "an unanchored stage takes its shape's home"
        );
    }

    /// Two asks in one filter whose shapes are homed apart are refused `ask_scope_conflict`,
    /// teaching both homes; the same asks on two stages are two questions, and admitted. Bites the
    /// homes arm.
    #[test]
    fn asks_in_one_filter_homed_apart_are_a_scope_conflict() {
        let there = ShapeHome {
            anchor_table: "kb_cogmaps".to_string(),
            anchor_id: Uuid::from_u128(102),
        };
        let shapes = loaded(vec![
            measurement(1),
            shape_at(2, &there, json!({ "properties": { "unit": {} } })),
        ]);
        let one_stage = answered_by_find(vec![selecting(
            "a",
            vec![asking(1, "unit"), asking(2, "unit")],
            None,
        )]);
        let rs = super::validate(&one_stage, &mut shapes.session())
            .expect_err("one resource has one home");
        assert_eq!(reasons_of(&rs), vec![RefusalReason::AskScopeConflict]);
        assert_eq!(
            rs[0].teaches.as_ref().map(|t| t.homes.clone()),
            Some(vec![home(), there])
        );

        let two_stages = answered_by_find(vec![
            selecting("a", vec![asking(1, "unit")], None),
            selecting("b", vec![asking(2, "unit")], None),
        ]);
        assert!(super::validate(&two_stages, &mut shapes.session()).is_ok());
    }

    // ── Budgets and caps ─────────────────────────────────────────────────────────────────────

    /// An ask's values count toward the composition's predicate-value budget: 32 values of 16,000
    /// bytes (512,000) fit 524,288, and a 33rd tips it. Bites `ArtifactAsk::value_bytes` left out
    /// of the shape pass's sum: the 33rd is then admitted.
    #[test]
    fn an_asks_values_count_toward_the_composition_value_budget() {
        let value = |i: usize| json!(format!("{i:04}{}", "x".repeat(15_994)));
        let ask_of = |n: usize| ArtifactAsk {
            predicates: vec![ArtifactPredicate {
                path: vec!["unit".to_string()],
                op: PropertyOp::Contains {
                    values: (0..n).map(value).collect(),
                },
            }],
            ..asking(1, "unit")
        };
        assert_eq!(ask_of(32).value_bytes(), 512_000);
        assert_eq!(ask_of(33).value_bytes(), 528_000);
        let budget_refusals = |n: usize| {
            validate_shape(&answered_by_find(vec![selecting(
                "a",
                vec![ask_of(n)],
                None,
            )]))
            .iter()
            .filter(|r| r.reason == RefusalReason::PropertyValueBudgetExceeded)
            .count()
        };
        assert_eq!(budget_refusals(32), 0);
        assert_eq!(budget_refusals(33), 1);
    }

    /// The request caps are decided before any shape is read: the shapes to load, or the refusal
    /// — the same one `validate` and the offline check give — and over a cap nothing is walked.
    /// Bites either cap removed: the over-cap composition then names its shapes to load.
    #[test]
    fn the_request_caps_refuse_before_any_shape_is_read() {
        let shapes = loaded(vec![measurement(1)]);
        let on_one_stage =
            |asks: Vec<ArtifactAsk>| answered_by_find(vec![selecting("a", asks, None)]);

        // Distinct asks — a stage may not repeat one — at exactly the cap.
        let within = on_one_stage((0..MAX_ASKS_PER_REQUEST).map(unit_is).collect());
        assert_eq!(shapes_to_load(&within), Ok(BTreeSet::from([sid(1)])));
        assert!(super::validate(&within, &mut shapes.session()).is_ok());

        let too_many_asks = on_one_stage(vec![asking(1, "unit"); MAX_ASKS_PER_REQUEST + 1]);
        let too_many_shapes = on_one_stage(
            (1..=MAX_ASKED_SHAPES as u128 + 1)
                .map(|i| asking(i, "unit"))
                .collect(),
        );
        for (c, says) in [
            (&too_many_asks, "asks between them"),
            (&too_many_shapes, "distinct shapes"),
        ] {
            let caps = shapes_to_load(c).expect_err("over a cap");
            assert_eq!(reasons_of(&caps), vec![RefusalReason::TooManyFilterValues]);
            assert!(caps[0].detail.contains(says), "{}", caps[0].detail);
            let (built, full) = counted(&WALKS_BUILT, || super::validate(c, &mut shapes.session()));
            assert_eq!(built, 0, "nothing is walked past a cap");
            assert_eq!(full.unwrap_err(), caps, "and nothing else is refused");
            assert_eq!(validate_shape(c), caps, "the offline check says the same");
        }
    }

    /// An ask of shape 1 that `unit` contains `u{n}`: the `n`th of a run of distinct asks.
    fn unit_is(n: usize) -> ArtifactAsk {
        ArtifactAsk {
            predicates: vec![ArtifactPredicate {
                path: vec!["unit".to_string()],
                op: PropertyOp::Contains {
                    values: vec![json!(format!("u{n}"))],
                },
            }],
            ..asking(1, "unit")
        }
    }

    /// A stage that asks one question twice is refused `duplicate_set_member` at the stage, and so
    /// is one whose two asks differ only by spelling a default (`intent: []` beside the default
    /// intents written out) or by naming the default intents in the other order: equality is the
    /// validated bind, canonical in its terms and defaults — what the statement would run. Two different asks on one
    /// stage, and one ask on each of two stages, are admitted. The refusal names positions in
    /// `artifact_filter`, not among the admitted asks.
    ///
    /// Bites the repeat check removed (every repeating stage validates), the caller's term order
    /// kept (the reordered case validates), and positions counted among the admitted asks (`[0]`
    /// and `[1]` where the filter's are `[1]` and `[2]`).
    #[test]
    fn a_stage_that_repeats_an_ask_is_refused() {
        let shapes = loaded(vec![measurement(1)]);
        let spelled = ArtifactAsk {
            intent: vec!["current".to_string(), "member".to_string()],
            ..asking(1, "unit")
        };
        let reordered = ArtifactAsk {
            intent: vec!["member".to_string(), "current".to_string()],
            ..asking(1, "unit")
        };
        for (asks, what) in [
            (
                vec![asking(1, "unit"), asking(1, "unit")],
                "the same ask twice",
            ),
            (vec![asking(1, "unit"), spelled], "a default spelled out"),
            (
                vec![asking(1, "unit"), reordered],
                "the default intents in another order",
            ),
        ] {
            let c = answered_by_find(vec![selecting("a", asks, None)]);
            let rs = super::validate(&c, &mut shapes.session()).expect_err(what);
            assert_eq!(
                reasons_of(&rs),
                vec![RefusalReason::DuplicateSetMember],
                "{what}"
            );
            assert_eq!(rs[0].stage, Some(stage("a")));
        }

        // A refused ask ahead of the repeat does not shift the positions the refusal names.
        let shifted = answered_by_find(vec![selecting(
            "a",
            vec![asking(1, "units"), asking(1, "unit"), asking(1, "unit")],
            None,
        )]);
        let rs = super::validate(&shifted, &mut shapes.session())
            .expect_err("a refused ask and a repeat");
        let repeat = rs
            .iter()
            .find(|r| r.reason == RefusalReason::DuplicateSetMember)
            .expect("the repeat is refused beside the refused ask");
        assert!(
            repeat.detail.contains("`artifact_filter[1]`")
                && repeat.detail.contains("`artifact_filter[2]`"),
            "{}",
            repeat.detail
        );

        let different = answered_by_find(vec![selecting("a", vec![unit_is(1), unit_is(2)], None)]);
        assert!(super::validate(&different, &mut shapes.session()).is_ok());
        let two_stages = answered_by_find(vec![
            selecting("a", vec![asking(1, "unit")], None),
            selecting("b", vec![asking(1, "unit")], None),
        ]);
        assert!(super::validate(&two_stages, &mut shapes.session()).is_ok());
    }

    /// **A composition the shape pass refused for its text budget walks and keeps no ask.** One
    /// ask carries an intent term longer than `MAX_COMPOSITION_TEXT_BYTES`: the composition is
    /// refused `text_budget_exceeded`, and no ask is read into the session — no walk is built, no
    /// ask's own refusal (here `unknown_artifact_intent`) is raised, and validating the same plan
    /// again through the same session answers nothing from its memo, because nothing was kept. So
    /// what a session keeps stays inside the budgets `MAX_ASKS_PER_REQUEST` is sized against.
    ///
    /// The offline check refuses the same plan with the same refusals: over the budget it reads no
    /// ask's form either.
    ///
    /// Bites `validate` validating asks regardless of the budget refusals (a walk is built, the
    /// intent is refused beside the budget, and the second pass is answered from the memo), and
    /// `check_forms` reading forms regardless (the offline list gains `unknown_artifact_intent`).
    #[test]
    fn a_composition_over_its_text_budget_walks_and_keeps_no_ask() {
        let shapes = loaded(vec![measurement(1)]);
        let over = ArtifactAsk {
            intent: vec!["x".repeat(MAX_COMPOSITION_TEXT_BYTES + 1)],
            ..asking(1, "unit")
        };
        let c = answered_by_find(vec![selecting("a", vec![over], None)]);
        let mut session = shapes.session();
        let (built, rs) = counted(&WALKS_BUILT, || super::validate(&c, &mut session));
        let rs = rs.expect_err("over the text budget");
        assert!(
            rs.iter()
                .any(|r| r.reason == RefusalReason::TextBudgetExceeded),
            "{rs:?}"
        );
        assert!(
            rs.iter()
                .all(|r| r.reason != RefusalReason::UnknownArtifactIntent),
            "no ask was validated: {rs:?}"
        );
        assert_eq!(built, 0, "no walk was built");
        assert_eq!(session.shapes_walked(), 0);
        assert_eq!(
            validate_shape(&c),
            rs,
            "the offline check refuses the same over-budget plan with the same refusals"
        );
        let _ = super::validate(&c, &mut session);
        assert_eq!(
            session.answered_again(),
            0,
            "nothing was kept to answer from"
        );
    }

    /// A NUL in a value is refused at the stage by the full validator and the offline check alike,
    /// before anything is bound. `include_folded: true` is refused at the stage by the full
    /// validator only: it is well-formed, and whether it is served is the server's to say, so the
    /// offline check passes it. Bites `include_folded` moved back into the form check: the offline
    /// check refuses it.
    #[test]
    fn a_nul_is_refused_offline_and_include_folded_by_the_server_alone() {
        let shapes = loaded(vec![measurement(1)]);
        let folded = ArtifactAsk {
            include_folded: true,
            ..asking(1, "unit")
        };
        let nul = ArtifactAsk {
            predicates: vec![ArtifactPredicate {
                path: vec!["unit".to_string()],
                op: PropertyOp::Contains {
                    values: vec![json!({ "nested": ["ms\u{0}"] })],
                },
            }],
            ..asking(1, "unit")
        };
        for (ask, reason, says, offline) in [
            (
                folded,
                RefusalReason::FilterNotApplicable,
                "include_folded",
                false,
            ),
            (nul, RefusalReason::UnstorableValue, "U+0000", true),
        ] {
            let c = answered_by_find(vec![selecting("a", vec![ask], None)]);
            let full = super::validate(&c, &mut shapes.session()).unwrap_err();
            assert_eq!(reasons_of(&full), vec![reason.clone()], "{full:?}");
            assert_eq!(full[0].stage, Some(stage("a")));
            assert!(full[0].detail.contains(says), "{}", full[0].detail);
            let shape_only = validate_shape(&c);
            if offline {
                assert_eq!(shape_only, full, "the offline check says the same");
            } else {
                assert!(
                    shape_only.is_empty(),
                    "a capability of the server is not refused offline: {shape_only:?}"
                );
            }
        }
    }

    /// The offline check refuses an ask's form and never its shape or what the server serves: a
    /// malformed ask's form refusals at its stage, and nothing for a well-formed ask naming a shape
    /// it cannot load and asking `include_folded` — which the server, holding no such shape and
    /// serving no folded artifacts, refuses `shape_not_askable` and `filter_not_applicable`. Every
    /// offline refusal is one the server gives too.
    #[test]
    fn the_offline_check_refuses_an_asks_form_and_never_its_shape() {
        let mut malformed = asking(1, "unit");
        malformed.predicates.push(ArtifactPredicate {
            path: vec![],
            op: PropertyOp::HasKey,
        });
        malformed.intent = vec!["favourite".to_string()];
        let unserved = ArtifactAsk {
            include_folded: true,
            ..asking(2, "undeclared")
        };
        let c = answered_by_find(vec![selecting("a", vec![malformed, unserved], None)]);

        let offline = validate_shape(&c);
        assert_eq!(
            reasons_of(&offline),
            vec![
                RefusalReason::UnknownArtifactIntent,
                RefusalReason::EmptyArtifactPath
            ]
        );
        assert!(offline.iter().all(|r| r.stage == Some(stage("a"))));

        let full = super::validate(&c, &mut ShapeContext::empty().session()).unwrap_err();
        assert!(full
            .iter()
            .any(|r| r.reason == RefusalReason::ShapeNotAskable));
        assert!(
            full.iter()
                .any(|r| r.reason == RefusalReason::FilterNotApplicable
                    && r.stage == Some(stage("a"))
                    && r.detail.contains("include_folded")),
            "the server declines what it does not serve: {full:?}"
        );
        for r in &offline {
            assert!(full.contains(r), "{r:?} is the server's too: {full:?}");
        }
    }

    // ── The gate and the seal, through one session ───────────────────────────────────────────

    /// A shape of two properties, `p0` and `p1`.
    fn two_paths(id: u128) -> LoadedShape {
        shape_at(
            id,
            &home(),
            json!({ "properties": { "p0": { "type": "string" }, "p1": { "type": "string" } } }),
        )
    }

    /// The `n`th (`1 <= n < 64`) of a run of asks naming both of [`two_paths`]'s paths, each with
    /// its own subset of the intents and shape states: different asks, walking the same paths.
    fn two_path_ask(id: u128, n: usize) -> ArtifactAsk {
        let pick = |terms: &[&str], bits: usize| -> Vec<String> {
            terms
                .iter()
                .enumerate()
                .filter(|(i, _)| ((bits >> i) & 1) == 1)
                .map(|(_, t)| t.to_string())
                .collect()
        };
        ArtifactAsk {
            shape: sid(id),
            predicates: ["p0", "p1"]
                .iter()
                .map(|p| ArtifactPredicate {
                    path: vec![p.to_string()],
                    op: PropertyOp::HasKey,
                })
                .collect(),
            intent: pick(&ARTIFACT_INTENTS, n & 7),
            include_folded: false,
            shape_states: pick(&ASKABLE_SHAPE_STATES, (n >> 3) & 7),
        }
    }

    /// **A many-stage composition over one shape costs about one walk, across the gate and the
    /// seal** — when both validate through one session, as `prepare` must. The gate builds the
    /// shape's walk once and reaches the paths one ask alone reaches, however many stages ask; the
    /// seal re-validates the identical asks, is answered from the gate's memo for every one of
    /// them, builds nothing and reaches nothing, and seals what the gate sealed.
    ///
    /// Bites a fresh session for the seal: it builds the walk again and its memo answers nothing.
    /// Bites a session per stage inside `validate`: the gate builds the walk once per stage.
    #[test]
    fn a_many_stage_composition_over_one_shape_costs_one_walk_across_gate_and_seal() {
        const STAGES: usize = 16;
        let shapes = loaded(vec![two_paths(1)]);
        let c = answered_by_find(
            (0..STAGES)
                .map(|i| selecting(&format!("sel{i}"), vec![two_path_ask(1, i + 1)], None))
                .collect(),
        );
        let one_ask = {
            let mut alone = shapes.session();
            let before = paths_reached();
            alone
                .validate(&two_path_ask(1, 1))
                .expect("fits a request alone");
            paths_reached() - before
        };
        assert_eq!(one_ask, 2, "one ask reaches its two paths");

        let mut session = shapes.session();
        let start = paths_reached();
        let (built, (enumerated, gate)) = counted(&WALKS_BUILT, || {
            counted(&VOCABULARIES_ENUMERATED, || {
                super::validate(&c, &mut session)
            })
        });
        let gate = gate.expect("the gate admits every stage");
        assert_eq!(
            (built, enumerated),
            (1, 0),
            "one walk built, no vocabulary read"
        );
        assert_eq!(
            paths_reached() - start,
            one_ask,
            "{STAGES} stages cost what one ask costs"
        );

        let after_gate = paths_reached();
        assert_eq!(
            session.answered_again(),
            0,
            "the gate answered every ask afresh"
        );
        let (built, seal) = counted(&WALKS_BUILT, || super::validate(&c, &mut session));
        let answered = session.answered_again();
        let seal = seal.expect("the seal admits what the gate admitted");
        assert_eq!(built, 0, "the seal builds no walk");
        assert_eq!(
            answered, STAGES,
            "every ask the seal re-validated was answered from the gate's memo"
        );
        assert_eq!(paths_reached(), after_gate, "and reached nothing");
        for i in 0..STAGES {
            let s = stage(&format!("sel{i}"));
            assert_eq!(seal.asks(&s).len(), 1);
            assert_eq!(gate.asks(&s), seal.asks(&s), "sealed alike at {s:?}");
        }
    }

    // ---- `list-resources-with` ----------------------------------------------------------------

    /// A `list-resources-with` stage with `order` set, for the tests whose subject is the order.
    /// **The two offline passes together raise what the server raises.** For ask-free plans,
    /// `validate_shape` plus `validate_capability` is the same multiset of `(stage, reason, detail)`
    /// as the full `validate` the server runs, so `temper query --check`'s two tiers answer what the
    /// server would refuse, with the same typed refusals. A capability finding never appears in the
    /// shape tier.
    ///
    /// FAILS IF: `validate_capability` skips a half `validate` runs, or gates one differently.
    #[test]
    fn the_offline_passes_together_raise_what_the_server_raises() {
        fn key(e: &PlanRefusal) -> (Option<String>, String, String) {
            (
                e.stage.as_ref().map(|s| s.as_str().to_string()),
                format!("{:?}", e.reason),
                e.detail.clone(),
            )
        }
        let mut on_find = act("hits", ActName::FindExact, None);
        if let StageNode::Act(inv) = &mut on_find {
            inv.resource_filter = Some(ResourceFilter {
                doc_type: vec!["task".into()],
                ..Default::default()
            });
        }
        let mut unknown = act("sel", ActName::FindResourcesWith, None);
        if let StageNode::Act(inv) = &mut unknown {
            inv.resource_filter = Some(
                serde_json::from_value(serde_json::json!({"created_at": {}})).expect("parses"),
            );
        }
        let plans = vec![
            ("a filter on a find act", plan(vec![on_find], vec!["hits"])),
            ("an unknown filter field", plan(vec![unknown], vec!["sel"])),
            (
                "the unbuilt anti-act",
                plan(vec![act("a", ActName::Admit, None)], vec!["a"]),
            ),
            (
                "a cycle beside a capability finding",
                plan(
                    vec![
                        act("a", ActName::FindExact, upstream("b")),
                        act("b", ActName::FindExact, upstream("a")),
                    ],
                    vec!["a"],
                ),
            ),
            (
                "a clean plan",
                plan(vec![act("hits", ActName::FindExact, None)], vec!["hits"]),
            ),
        ];
        for (what, c) in plans {
            let shape = super::validate_shape(&c);
            let capability = super::validate_capability(&c);
            let mut offline: Vec<_> = shape.iter().chain(&capability).map(key).collect();
            let mut server: Vec<_> = validate(&c)
                .err()
                .unwrap_or_default()
                .iter()
                .map(key)
                .collect();
            offline.sort();
            server.sort();
            assert_eq!(offline, server, "{what}");
            // The tiers are disjoint: shape refusals stay in shape.
            let shape_keys: Vec<_> = shape.iter().map(key).collect();
            assert!(
                capability.iter().all(|e| !shape_keys.contains(&key(e))),
                "{what}: a capability finding repeated in the shape tier"
            );
        }
    }

    /// **The capability pass admits exactly the filter slots the registry declares, act by act.**
    /// The admitted set is derived from `accepts_filters`, never restated: for every declared act
    /// and every `resource_filter` field (and the empty filter), the pass raises
    /// `FilterNotApplicable` if and only if the act does not declare `FilterField::Resource`, and
    /// likewise for `edge_filter` and `FilterField::Edge`.
    ///
    /// FAILS IF: the pass decides the resource slot by act name again (the three ranked find acts
    /// declared `[Resource]` while the pass refused them), or a declaration changes without the
    /// pass following it.
    #[test]
    fn the_capability_pass_admits_exactly_the_filters_the_registry_declares() {
        use crate::types::query::filter::{FilterField, RESOURCE_FILTER_FIELDS};
        use crate::types::query::registry::{declaration, search_family};

        let sample = |field: &str| -> serde_json::Value {
            match field {
                "doc_type" | "tags" => serde_json::json!(["x"]),
                "facets" => serde_json::json!([{"key": "k", "value": "v"}]),
                "properties" => serde_json::json!([{"key": "k", "op": {"op": "has_key"}}]),
                "created" | "updated" => serde_json::json!({"from": "2026-01-01T00:00:00Z"}),
                _ => serde_json::json!("x"),
            }
        };
        let not_applicable = |c: &Composition| -> Vec<PlanRefusal> {
            validate(c)
                .err()
                .unwrap_or_default()
                .into_iter()
                .filter(|e| e.reason == RefusalReason::FilterNotApplicable)
                .collect()
        };
        let with = |a: &ActName, set: &dyn Fn(&mut ActInvocation)| -> Composition {
            let mut node = act("s", a.clone(), None);
            if let StageNode::Act(inv) = &mut node {
                set(inv);
            }
            plan(vec![node], vec!["s"])
        };

        let acts: Vec<ActName> = search_family().into_iter().map(|d| d.name).collect();
        assert!(acts.len() >= 7, "every declared act is walked: {acts:?}");
        for a in &acts {
            let decl = declaration(a).expect("a family member is declared");
            let admits_resource = decl.accepts_filters.contains(&FilterField::Resource);
            let mut filters: Vec<(String, ResourceFilter)> = RESOURCE_FILTER_FIELDS
                .iter()
                .map(|field| {
                    let f: ResourceFilter =
                        serde_json::from_value(serde_json::json!({ *field: sample(field) }))
                            .unwrap_or_else(|e| panic!("`{field}` sample parses: {e}"));
                    assert!(f.unrecognized.is_empty(), "`{field}` is a declared field");
                    (field.to_string(), f)
                })
                .collect();
            filters.push(("resource_filter".to_string(), ResourceFilter::default()));
            for (field, f) in filters {
                let c = with(a, &|inv| inv.resource_filter = Some(f.clone()));
                let hit = not_applicable(&c);
                if admits_resource {
                    assert!(
                        hit.is_empty(),
                        "{a:?} declares Resource, `{field}`: {hit:?}"
                    );
                } else {
                    assert_eq!(hit.len(), 1, "{a:?} declines `{field}` once: {hit:?}");
                    assert!(
                        hit[0].detail.contains(&format!("`{field}`")),
                        "{a:?}: the refusal names `{field}`: {}",
                        hit[0].detail
                    );
                }
            }

            let admits_edge = decl.accepts_filters.contains(&FilterField::Edge);
            let c = with(a, &|inv| {
                inv.edge_filter = Some(EdgeFilter {
                    labels: vec!["x".to_string()],
                    ..Default::default()
                })
            });
            let hit = not_applicable(&c);
            assert_eq!(
                hit.is_empty(),
                admits_edge,
                "{a:?}: an edge filter is refused iff Edge is undeclared: {hit:?}"
            );
        }
    }

    fn list_stage(name: &str, input: Option<StageInput>) -> StageNode {
        act(name, ActName::ListResourcesWith, input)
    }

    /// It is RETURNABLE — no `stage_not_returnable`, because it orders by `created_epoch` — and it
    /// needs no intention, so a plan carrying none is legal rather than `missing_intention`.
    #[test]
    fn list_resources_with_is_returnable_and_asks_no_question() {
        let node = list_stage("rows", None);
        if let StageNode::Act(inv) = &node {
            assert!(inv.intention.is_none(), "the fixture carries no question");
        }
        let v = validate(&plan(vec![node], vec!["rows"]))
            .unwrap_or_else(|rs| panic!("a list stage is returnable as it stands: {rs:?}"));
        assert_eq!(v.returns().len(), 1);
    }

    /// The resource filter is admitted in full on this act, as on the selection — every field.
    #[test]
    fn list_resources_with_admits_every_resource_filter_field() {
        let mut node = list_stage("rows", None);
        if let StageNode::Act(inv) = &mut node {
            inv.resource_filter = Some(ResourceFilter {
                doc_type: vec!["task".to_string()],
                tags: vec!["coordination".to_string()],
                stage: Some("backlog".to_string()),
                status: Some("open".to_string()),
                owner: Some("@me".to_string()),
                title_contains: Some("claim".to_string()),
                properties: vec![PropertyPredicate {
                    key: "state".to_string(),
                    op: PropertyOp::HasKey,
                }],
                ..Default::default()
            });
        }
        validate(&plan(vec![node], vec!["rows"]))
            .unwrap_or_else(|rs| panic!("every field narrows the list: {rs:?}"));
    }

    /// A resource bound — caller ids or an upstream SELECTION — is admitted, which is what makes a
    /// combinator's output returnable. A seed is refused: this act narrows, it does not grow.
    #[test]
    fn list_resources_with_takes_a_resource_bound_and_refuses_a_seed() {
        validate(&plan(
            vec![list_stage("rows", Some(caller_ids(IdKind::Resource)))],
            vec!["rows"],
        ))
        .unwrap_or_else(|rs| panic!("caller resource ids bound the list: {rs:?}"));

        let ready = act("ready", ActName::FindResourcesWith, None);
        let claimed = act("claimed", ActName::FindResourcesWith, None);
        let open = StageNode::Combine(CombineNode {
            name: stage("open"),
            op: CombineOp::Difference,
            inputs: vec![stage("ready"), stage("claimed")],
        });
        validate(&plan(
            vec![ready, claimed, open, list_stage("rows", upstream("open"))],
            vec!["rows"],
        ))
        .unwrap_or_else(|rs| panic!("a difference comes back as rows through a bound: {rs:?}"));

        let seeded = act_with_relation(
            "rows",
            ActName::ListResourcesWith,
            Some(caller_ids(IdKind::Resource)),
            StageRelation::Seed,
        );
        let rs = validate(&plan(vec![seeded], vec!["rows"])).expect_err("a seed is refused");
        assert!(
            rs.iter()
                .any(|r| r.reason == RefusalReason::UnsupportedSeedKind
                    && r.stage.as_ref() == Some(&stage("rows"))),
            "{rs:?}"
        );
    }

    /// `order` is admitted on exactly the pinned population and refused `order_not_applicable` on
    /// every other act. The loop runs over the family MINUS a literal list, never over the acts
    /// whose flag says `false` — that filter would drop an act whose flag was flipped wrongly and
    /// stay green.
    #[test]
    fn an_order_is_refused_on_every_act_but_list_resources_with() {
        let accepting = [ActName::ListResourcesWith];
        let mut counted = 0;
        for d in crate::types::query::search_family() {
            let mut c = a_legal_single_stage_plan_over(d.name.clone());
            if let StageNode::Act(inv) = &mut c.stages[0] {
                inv.order = Some(crate::types::resource::SortOrder::Asc);
            }
            let refused_for_order = |rs: &[PlanRefusal]| {
                rs.iter().any(|r| {
                    r.reason == RefusalReason::OrderNotApplicable
                        && r.stage.as_ref() == Some(&stage("s"))
                })
            };
            let rs = validate(&c).map_or_else(|rs| rs, |_| vec![]);
            if accepting.contains(&d.name) {
                assert!(
                    !refused_for_order(&rs),
                    "{:?} admits an order: {rs:?}",
                    d.name
                );
            } else {
                counted += 1;
                assert!(
                    refused_for_order(&rs),
                    "{:?} must refuse an order: {rs:?}",
                    d.name
                );
                assert!(
                    rs.iter()
                        .filter(|r| r.reason == RefusalReason::OrderNotApplicable)
                        .all(|r| r.detail.contains("list-resources-with")),
                    "the refusal names where a caller-chosen order lives: {rs:?}"
                );
            }
        }
        assert_eq!(counted, 8, "every act in the family but one was checked");
        // Both directions run on the list act.
        for order in [
            crate::types::resource::SortOrder::Asc,
            crate::types::resource::SortOrder::Desc,
        ] {
            let mut node = list_stage("rows", None);
            if let StageNode::Act(inv) = &mut node {
                inv.order = Some(order);
            }
            validate(&plan(vec![node], vec!["rows"]))
                .unwrap_or_else(|rs| panic!("{order:?} is admitted: {rs:?}"));
        }
    }

    /// **A list stage feeds nothing.** Named as any later stage's input — a find act's bound, a
    /// walk's seed, another list's bound, and each operand of every combinator, the subtrahend
    /// above all — it is refused `stage_not_pipeable` on the CONSUMING stage, with a redirect to
    /// the selection.
    #[test]
    fn a_list_stage_is_refused_as_any_later_stages_input() {
        let page = || list_stage("page", None);
        let other = || act("other", ActName::FindResourcesWith, None);
        let combine = |op: CombineOp, inputs: [&str; 2]| {
            StageNode::Combine(CombineNode {
                name: stage("uses"),
                op,
                inputs: inputs.iter().map(|n| stage(n)).collect(),
            })
        };
        let seeded = act_with_relation(
            "uses",
            ActName::FollowFrom,
            upstream("page"),
            StageRelation::Seed,
        );
        let cases: Vec<(&str, Vec<StageNode>)> = vec![
            (
                "a find act's bound",
                vec![page(), act("uses", ActName::FindExact, upstream("page"))],
            ),
            (
                "find-about-within's bound",
                vec![
                    page(),
                    act("uses", ActName::FindAboutWithin, upstream("page")),
                ],
            ),
            ("a walk's seed", vec![page(), seeded]),
            (
                "another list's bound",
                vec![page(), list_stage("uses", upstream("page"))],
            ),
            (
                "a union operand",
                vec![
                    page(),
                    other(),
                    combine(CombineOp::Union, ["page", "other"]),
                ],
            ),
            (
                "an intersect operand",
                vec![
                    page(),
                    other(),
                    combine(CombineOp::Intersect, ["other", "page"]),
                ],
            ),
            (
                "a difference's subtrahend",
                vec![
                    page(),
                    other(),
                    combine(CombineOp::Difference, ["other", "page"]),
                ],
            ),
            (
                "a difference's minuend",
                vec![
                    page(),
                    other(),
                    combine(CombineOp::Difference, ["page", "other"]),
                ],
            ),
        ];
        for (position, stages) in cases {
            let rs =
                validate(&plan(stages, vec!["page"])).expect_err("a page piped onward is refused");
            let pipeable: Vec<&PlanRefusal> = rs
                .iter()
                .filter(|r| r.reason == RefusalReason::StageNotPipeable)
                .collect();
            assert_eq!(pipeable.len(), 1, "{position}: one refusal: {rs:?}");
            assert_eq!(
                pipeable[0].stage.as_ref(),
                Some(&stage("uses")),
                "{position}: the consuming stage is refused"
            );
            assert!(
                pipeable[0].detail.contains("find-resources-with")
                    && pipeable[0].detail.contains("`page`"),
                "{position}: the redirect names the selection and the page: {rs:?}"
            );
        }
        // And returning the page beside a selection-fed plan is not refused for it.
        validate(&plan(
            vec![
                page(),
                other(),
                act("hits", ActName::FindExact, upstream("other")),
            ],
            vec!["page", "hits"],
        ))
        .unwrap_or_else(|rs| panic!("a returned page that feeds nothing is legal: {rs:?}"));
    }

    /// The resource-filter refusal on every other act names both selection-shaped acts, so a
    /// caller who wants the rows is not sent only to the act that cannot return them.
    #[test]
    fn the_resource_filter_redirect_names_both_acts_that_admit_it() {
        let mut node = act("s", ActName::FindExact, Some(caller_ids(IdKind::Resource)));
        if let StageNode::Act(inv) = &mut node {
            inv.resource_filter = Some(ResourceFilter {
                tags: vec!["x".to_string()],
                ..Default::default()
            });
        }
        let rs = validate(&plan(vec![node], vec!["s"])).expect_err("find-exact refuses it");
        assert!(
            rs.iter()
                .any(|r| r.reason == RefusalReason::FilterNotApplicable
                    && r.detail.contains("find-resources-with")
                    && r.detail.contains("list-resources-with")),
            "{rs:?}"
        );
    }

    /// Returning a selection is still refused, and the refusal now names the act that returns its
    /// rows, so it is not a dead end.
    #[test]
    fn returning_a_selection_is_refused_with_a_redirect_to_the_list() {
        let rs = validate(&plan(
            vec![act("sel", ActName::FindResourcesWith, None)],
            vec!["sel"],
        ))
        .expect_err("a selection is not returnable");
        assert!(
            rs.iter()
                .any(|r| r.reason == RefusalReason::StageNotReturnable
                    && r.detail.contains("list-resources-with")),
            "{rs:?}"
        );
    }
}
