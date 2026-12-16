//! Expressibility — is this a well-formed composition?
//!
//! **This module may not consult act declarations.** A refusal raised here must be true of the
//! plan and the published wire contract alone, so that a client running it against a NEWER server
//! cannot refuse a plan that server would run. Version skew is structural in this project: a
//! released CLI binary carries a `search_family()` older than the server's, and
//! `CALLABLE_FRAGMENTS` — which decides `NotSeparablyReachable` — is exactly what later beats
//! widen.
//!
//! **That rule wants two guards, because one is not enough.** Scanning this module's source for a
//! route to the act registry is the obvious one, and it is not sufficient: six sites in the
//! capability pass read no declaration at all and are nonetheless pure door capability — each
//! refuses something THIS door has not built (a compiler slot, a fragment parameter, a hydrated
//! section), and [`super::capability`] lists the six and what retires each — so a source scan
//! alone would happily let them sit here. What this pass raises has to be pinned as
//! well, and **pinned per SITE — counts, not a set of reasons.**
//!
//! **Two variants straddle the seam**, and each is why the pin is over sites rather than variants:
//!
//! - [`RefusalReason::BoundTermNotApplicable`] — its negative-value site is here; its range and
//!   admission sites are in [`super::capability`].
//! - [`RefusalReason::AnchorTakesOneId`] — its ZERO-id site is here; its more-than-one site is in
//!   [`super::capability`], because a pair holding one id is today's fragment shape and an
//!   `anchor_ids uuid[]` retires it.
//!
//! Over a SET, either module's site migrating into this one would change nothing, because the
//! reason is in the set already. Over counts, this module's tally for that reason goes 1 → 2 and
//! the guard fails. The classification is a judgment, and a judgment needs a pin rather than an
//! inference.
//!
//! [`RefusalReason::FilterNotApplicable`] is not a second straddling variant, despite looking like
//! one — all six of its sites are capability. What differs among those six is whether the
//! limitation is permanent or not-yet-built, which is a fact about *retirement*, not about which
//! pass may raise it.
//!
//! The converse rule, and what lives on the other side of the seam, is in [`super::capability`].

use std::collections::{BTreeMap, BTreeSet};

use crate::types::artifact_ask::ArtifactAsk;
use crate::types::query::act::ActName;
use crate::types::query::composition::{
    Composition, StageNode, MAX_EMBEDDING_DIM, MAX_EMBEDDING_NORM, MAX_INTENTION_QUERY_BYTES,
    MAX_STAGES, MIN_EMBEDDING_NORM,
};
use crate::types::query::disposition::RefusalReason;
use crate::types::query::envelope::ActInvocation;
use crate::types::query::filter::{
    earliest_storable_timestamp, json_string_bytes, property_value_bytes, property_value_nodes,
    worst_case_string_bytes, worst_case_value_bytes, PropertyOp, PropertyPredicate, TimeRange,
    EDGE_COLUMN_FIELDS, MAX_COMPOSITION_PROPERTY_VALUE_BYTES, MAX_COMPOSITION_TEXT_BYTES,
    MAX_FILTER_STRING_BYTES, MAX_FILTER_VALUES, MAX_PROPERTY_VALUE_BYTES, MAX_PROPERTY_VALUE_NODES,
    MAX_TITLE_CONTAINS_BYTES, RESOURCE_COLUMN_FIELDS,
};
use crate::types::query::id_set::{IdKind, MAX_ID_SET_IDS};
use crate::types::query::stage::{StageInput, StageName, StageRelation};
use crate::types::resource_view::ResourceSection;

use super::{index_by_name, refusal, term_wire_name, wire_name, PlanRefusal};

/// An act's inputs: one set per relation, and there are two relations.
const MAX_STAGE_INPUTS: usize = 2;

/// The longest unknown act name a refusal repeats back. Every declared act name is under 32 bytes.
const MAX_ECHOED_ACT_BYTES: usize = 64;

/// Kahn's topological sort over the resolvable edges. `None` iff a cycle prevents a total order.
fn topo_order(by_name: &BTreeMap<&str, &StageNode>) -> Option<Vec<StageNode>> {
    let mut indegree: BTreeMap<&str, usize> = by_name.keys().map(|k| (*k, 0usize)).collect();
    let mut dependents: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for (&name, node) in by_name {
        for up in node.upstream_names() {
            if by_name.contains_key(up.as_str()) {
                *indegree.get_mut(name).expect("name is in the map") += 1;
                dependents.entry(up.as_str()).or_default().push(name);
            }
        }
    }

    let mut queue: Vec<&str> = by_name
        .keys()
        .copied()
        .filter(|n| indegree[n] == 0)
        .collect();
    let mut ordered_names: Vec<&str> = Vec::new();
    let mut i = 0;
    while i < queue.len() {
        let n = queue[i];
        i += 1;
        ordered_names.push(n);
        if let Some(deps) = dependents.get(n) {
            for &d in deps {
                let e = indegree.get_mut(d).expect("dependent is in the map");
                *e -= 1;
                if *e == 0 {
                    queue.push(d);
                }
            }
        }
    }

    if ordered_names.len() != by_name.len() {
        return None;
    }
    Some(
        ordered_names
            .into_iter()
            .map(|n| (*by_name[n]).clone())
            .collect(),
    )
}

/// Every expressibility refusal, plus the topological order when the DAG admits one.
///
/// The order is returned rather than recomputed by the caller because [`super::validate`] needs
/// exactly the same one, and two sorts of the same graph are two things that can disagree.
pub(super) fn validate_shape_indexed(
    c: &Composition,
) -> (Vec<PlanRefusal>, Option<Vec<StageNode>>) {
    let mut errs: Vec<PlanRefusal> = Vec::new();

    // **A composition with no stages asks nothing.** `[added — 2026-08-09]` The contract declares
    // `stages: minItems 1` and nothing enforced it: an empty plan validated cleanly, compiled to a
    // zero-arm statement saved only by a fallback branch, and the compiler's comment beside that
    // fallback claimed it was "unreachable through `validate`, which refuses an empty `stages`" —
    // which was simply untrue. Found in review. Refusing here is what makes that sentence true.
    if c.stages.is_empty() {
        errs.push(refusal(
            None,
            RefusalReason::NoStages,
            "a composition must declare at least one stage; this one asks nothing",
        ));
    }

    // **And the ceiling the floor never had.** `[added — 2026-08-26]` Composition-level like
    // `no-stages`, and raised BEFORE anything else so an oversized plan is not first walked,
    // indexed and topologically sorted in order to be told it is too large.
    //
    // **This is the pass that costs nothing, and that is the point of raising it here.**
    // `query_read::prepare` runs the shape pass as the gate before `embed_missing_intentions`, so
    // a plan refused here pays no ONNX and never reaches a connection. It covers the HTTP API, MCP
    // `run_query` and `temper query --check` from one site, because all three route through
    // `validate`.
    //
    // Legal in shape only because [`MAX_STAGES`] is published as `max_items` on the field — see
    // the comment there. Without that, a server that raised its cap would leave every stale
    // `--check` refusing plans the server runs, which is the one thing this module may not do.
    //
    // **The early return is the one place this module answers with the first refusal rather than
    // every one**, and it is the same bound one level up: the remaining checks are per-stage, so
    // an over-cap plan produces an over-cap REFUSAL LIST, and a 400 body grows without limit in
    // exactly the direction being closed. Returning `None` for the order is not a special case
    // either — it is what a cycle already returns, so `validate` handles this plan on the path it
    // already has: `validate_returns` still runs, the per-stage half does not.
    if c.stages.len() > MAX_STAGES {
        errs.push(refusal(
            None,
            RefusalReason::TooManyStages,
            format!(
                "a composition may declare at most {MAX_STAGES} stages; this one declares {}",
                c.stages.len()
            ),
        ));
        return (errs, None);
    }

    // **Lists that must be distinct, at their legal length.** `returns` and a combine stage's
    // `inputs` name distinct declared stages, so neither can legally exceed `MAX_STAGES`; an act's
    // `inputs` holds one set per relation, so never more than two. Every later check walks these
    // per entry, so an over-long list would answer with a refusal list many times its own size —
    // the stage ceiling's argument one level down. Refused once, here, with the same early return.
    {
        let mut long: Vec<String> = Vec::new();
        if c.outcome.returns.len() > MAX_STAGES {
            long.push(format!(
                "`outcome.returns` carries {} entries; at most {MAX_STAGES}",
                c.outcome.returns.len()
            ));
        }
        for node in &c.stages {
            match node {
                StageNode::Combine(cn) if cn.inputs.len() > MAX_STAGES => long.push(format!(
                    "stage `{}` combines {} inputs; at most {MAX_STAGES}",
                    node.name().as_str(),
                    cn.inputs.len()
                )),
                StageNode::Act(inv) if inv.inputs.len() > MAX_STAGE_INPUTS => long.push(format!(
                    "stage `{}` carries {} inputs; at most {MAX_STAGE_INPUTS}, one per relation",
                    node.name().as_str(),
                    inv.inputs.len()
                )),
                _ => {}
            }
        }
        if !long.is_empty() {
            errs.push(refusal(None, RefusalReason::ListTooLong, long.join("; ")));
            return (errs, None);
        }
    }

    // **The predicate-value budget, summed over the whole composition.** Composition-level and
    // raised before the graph is read, like the stage ceiling above, so it holds beside a cycle
    // too. The per-value cap bounds one value; this bounds what the count caps multiply it by, and
    // keeps the largest legal composition inside the query door's body limit.
    // `MAX_COMPOSITION_PROPERTY_VALUE_BYTES` carries the arithmetic. An artifact ask's values bind
    // into SQL the same way and count in the same measure, `ArtifactAsk::value_bytes`.
    let predicate_bytes: usize = c
        .stages
        .iter()
        .filter_map(|node| match node {
            StageNode::Act(inv) => Some(inv),
            _ => None,
        })
        .map(|inv| {
            predicate_value_sizes(inv)
                .into_iter()
                .flat_map(|(_, _, sizes)| sizes)
                .map(|s| s.bytes)
                .sum::<usize>()
                + inv
                    .artifact_filter
                    .iter()
                    .map(ArtifactAsk::value_bytes)
                    .sum::<usize>()
        })
        .sum();
    if predicate_bytes > MAX_COMPOSITION_PROPERTY_VALUE_BYTES {
        errs.push(refusal(
            None,
            RefusalReason::PropertyValueBudgetExceeded,
            format!(
                "a composition's property-predicate values may total at most \
                 {MAX_COMPOSITION_PROPERTY_VALUE_BYTES} bytes; this one carries {predicate_bytes}"
            ),
        ));
    }

    // **Caller text at the worst encoder.** The per-string and per-value caps count the minimal
    // encoding; a client that escapes every non-ASCII character can send several times that.
    // `MAX_COMPOSITION_TEXT_BYTES` carries the arithmetic.
    let text: usize = c
        .stages
        .iter()
        .filter_map(|node| match node {
            StageNode::Act(inv) => Some(caller_text_bytes(inv)),
            _ => None,
        })
        .sum();
    if text > MAX_COMPOSITION_TEXT_BYTES {
        errs.push(refusal(
            None,
            RefusalReason::TextBudgetExceeded,
            format!(
                "a composition's caller text may total at most {MAX_COMPOSITION_TEXT_BYTES} bytes \
                 counted at the most expansive JSON encoding; this one carries {text}"
            ),
        ));
    }

    // **A composition with no returns answers nothing.** `[added — 2026-08-10]` The contract
    // declares `returns: minItems 1` and nothing enforced it: an empty `returns` compiled and ran,
    // answering 200 where the contract says 400 (audit finding F6). Composition-level, like
    // `no-stages` — the omission belongs to no stage.
    if c.outcome.returns.is_empty() {
        errs.push(refusal(
            None,
            RefusalReason::NoReturns,
            "a composition must return at least one stage; this one answers nothing",
        ));
    }

    // Distinct declared names (first wins) + duplicate detection. The map is built by
    // [`index_by_name`] so that this pass and the capability pass cannot index a duplicate-named
    // plan differently; the set below is its key set, tracked as the loop runs so the SECOND
    // occurrence of a name is the one refused.
    let by_name = index_by_name(c);
    let mut declared: BTreeSet<&str> = BTreeSet::new();
    for node in &c.stages {
        let n = node.name().as_str();
        if !declared.insert(n) {
            errs.push(refusal(
                Some(node.name()),
                RefusalReason::DuplicateStageName,
                format!("two stages share the name `{n}`"),
            ));
        }
    }

    // Combinator arity + dangling references.
    for node in &c.stages {
        if let StageNode::Combine(cn) = node {
            if cn.inputs.len() < 2 {
                errs.push(refusal(
                    Some(node.name()),
                    RefusalReason::CombinatorArity,
                    "a set combination needs two or more inputs",
                ));
            } else if cn.op.is_ordered() && cn.inputs.len() > 2 {
                // **The ceiling is the ORDERED ops', not `CombineNode`'s.** Keyed on
                // `CombineOp::is_ordered` rather than on `== Difference` so the rule and the
                // emitter read one declaration: an op added later states once whether its inputs
                // are a sequence, and inherits this refusal by saying so.
                //
                // `a EXCEPT b EXCEPT c` is `a − (b ∪ c)` in Postgres, so the fold would WORK — it
                // is refused because it would work invisibly. Folded, `b ∪ c` has no stage, hence
                // no tally, hence nothing in the trace saying how large the subtracting set was.
                // Same shape as `DuplicateInputRelation`, which refuses an implicit union of two
                // seeds for the same reason one node kind over.
                errs.push(refusal(
                    Some(node.name()),
                    RefusalReason::CombinatorArity,
                    format!(
                        "stage `{}` subtracts, which takes exactly two inputs and got {}; \
                         combine the sets to subtract into a `union` stage and subtract that, so \
                         the trace can report how many it removed",
                        node.name().as_str(),
                        cn.inputs.len()
                    ),
                ));
            }
        }
        // **A combinator naming one stage twice combines it once.** `[added — 2026-08-28, found in
        // review]` `CombineNode::inputs` carries no `max_items`, and cannot: the ceiling is
        // per-op and only the ordered ops have one — so for `union` and `intersect` a repeat was
        // the one way to make an unbounded list out of a bounded vocabulary: inputs must name
        // DECLARED stages, of which there are at most `MAX_STAGES`, so refusing repeats is what
        // bounds the field. A million repeated inputs validated cleanly at 4 MB.
        //
        // Exactly the argument `DuplicateSetMember` was invented for one field over, and missed
        // here because this list holds names rather than a closed enum. `break` for the same reason
        // the sibling checks do: an over-long list must not answer with an over-long refusal list.
        if let StageNode::Combine(cn) = node {
            let mut inputs_once: BTreeSet<&str> = BTreeSet::new();
            for input in &cn.inputs {
                if !inputs_once.insert(input.as_str()) {
                    errs.push(refusal(
                        Some(node.name()),
                        RefusalReason::DuplicateSetMember,
                        format!(
                            "stage `{}` names `{}` more than once among its inputs; combining a \
                             set with itself yields the set",
                            node.name().as_str(),
                            input.as_str()
                        ),
                    ));
                    break;
                }
            }
        }

        // `break` for the same reason the two checks above it do. `[added — 2026-08-28, found in
        // review]` This loop walks the SAME unbounded `CombineNode::inputs`, and the
        // `DuplicateSetMember` guard's `break` does not protect it: a repeat of an UNDECLARED name
        // trips that guard once and then falls through to here, which had no ceiling of its own. A
        // million repeats of one undeclared name is 4 MB of request and was a million refusals —
        // each carrying a `StageName` and a ~40-byte detail — built in memory and serialized whole
        // as a 400, on a function with ~1.7 vCPU. `prepare` runs `validate` twice, so the list was
        // built, dropped and built again.
        //
        // With the `break` the whole pass emits at most one dangling-reference refusal per node,
        // and nodes are bounded by `MAX_STAGES`. The cost is that a node naming two different
        // undeclared stages reports only the first — the same trade the sibling guards make, and
        // the right one: an over-long list must not be answered with an over-long refusal list.
        for up in node.upstream_names() {
            if !declared.contains(up.as_str()) {
                errs.push(refusal(
                    Some(node.name()),
                    RefusalReason::DanglingReference,
                    format!(
                        "stage `{}` references undeclared stage `{}`",
                        node.name().as_str(),
                        up.as_str()
                    ),
                ));
                break;
            }
        }
    }

    // A `returns` entry must name a declared stage.
    // **A stage may be named in `returns` at most once.**
    //
    // `[added — 2026-08-09]` A duplicate emitted one hit arm PER ENTRY, so every row of that stage
    // came back twice while its tally still said `produced: 1` — and because `returned` is keyed by
    // stage, only the LAST entry's `with` survived, silently discarding the other's. Two answers to
    // one question, one of them thrown away without a word. Found in review.
    let mut returned_once: BTreeSet<&str> = BTreeSet::new();
    for ret in &c.outcome.returns {
        // **A section named twice hydrates it once.** `[added — 2026-08-28, found in review]` The
        // vocabulary is closed (`ReturnSpec::ADMITTED_SECTIONS`), so without this the list is the
        // one way a caller turns a bounded vocabulary into an unbounded body — `[open_meta; 10_000]`
        // per return validated cleanly at 9.6 MB. Refused rather than deduplicated, for the reason
        // on the variant: a silent collapse answers a question nobody quite asked.
        //
        // Shape, and by the same test the duplicate-stage check below passes: a repeat is malformed
        // whatever this door hydrates. WHICH sections it offers is capability's question
        // (`SectionNotAvailable`), and the two compose — a caller repeating an unoffered section is
        // told both things at once, which is this contract's rule.
        //
        // **ONE refusal per `returns` entry, and the `break` is the whole reason this is not a
        // regression** `[added — 2026-08-28, found in review]`. Without it a repeated section
        // produces a refusal PER ELEMENT: `[open-meta; 350_000]` fits inside the declared body
        // limit and would answer with 350,000 refusals carrying a 110-character detail each — tens
        // of megabytes of 400, built in memory and serialized whole. That is the stage cap's own
        // argument turned against the caller (*"an over-cap plan produces an over-cap REFUSAL LIST,
        // and a 400 body grows without limit in exactly the direction being closed"*), and the
        // first draft of this check made exactly that mistake while the `edge_kinds` sibling
        // twenty lines down broke correctly.
        let mut sections_once: BTreeSet<&ResourceSection> = BTreeSet::new();
        for section in &ret.with {
            if !sections_once.insert(section) {
                errs.push(refusal(
                    Some(&ret.stage),
                    RefusalReason::DuplicateSetMember,
                    format!(
                        "stage `{}` names the `{}` section more than once in `with`; hydrating a \
                         section twice hydrates it once",
                        ret.stage.as_str(),
                        wire_name(section)
                    ),
                ));
                break;
            }
        }

        if !returned_once.insert(ret.stage.as_str()) {
            errs.push(refusal(
                Some(&ret.stage),
                RefusalReason::DuplicateReturnStage,
                format!(
                    "stage `{}` is named more than once in `returns`; a stage answers once, and \
                     two entries would duplicate its rows while only one `with` survived",
                    ret.stage.as_str()
                ),
            ));
        }
    }

    for ret in &c.outcome.returns {
        // **A combinator may not be RETURNED.** `[added — 2026-08-09]` Its rows come from two or
        // more acts, so the stage has no single act, no single `orders_by`, and no single
        // `score_kind` — and a returned stage's rows carry exactly one of each. Hydrating a union
        // would put two acts' rows into ONE ordered list, which is the merged list
        // `no-cross-act-ranking` exists to make unrepresentable.
        //
        // It was reachable and silent: `ValidationOutcome::of` SKIPS a combinator when computing
        // `will_return` (so the promise simply omitted it), the compiler emitted a hit arm for it
        // anyway, and the assembler dropped every row for want of a score kind — answering
        // `disposition: answered` with an empty list and a tally saying rows existed. Found in
        // review. Combining stays legal; asking for the combined rows back does not.
        // `[widened — 2026-08-14]` **The rule is about the CONSEQUENCE, and there are two routes
        // to it.** This gated on `Combine` alone under the name `CombinatorNotReturnable`, which
        // pinned the cause; `find-resources-with` reaches the identical defect by the other route,
        // selecting a set and ranking nothing. Renamed rather than joined by a sibling reason: two
        // reasons for one consequence would make a client's handling depend on which route
        // produced it, when the repair is the same either way.
        //
        // **Named acts, not a declaration lookup** — this module may not consult the registry (see
        // the header). The same shape as the intention check below, and safe under version skew
        // for the same reason: an older client parses an act it does not know as
        // `ActName::Other(..)`, matches nothing, and under-refuses. A client that over-refuses a
        // plan a newer server would run is the failure this rule exists to prevent, and this
        // cannot produce one.
        let unreturnable: Option<&str> = match by_name.get(ret.stage.as_str()) {
            Some(StageNode::Combine(_)) => Some(
                "combines other stages, so its rows have no single act to score them; return the \
                 stages it combines instead",
            ),
            Some(StageNode::Act(inv)) if matches!(inv.act, ActName::FindResourcesWith) => Some(
                "selects a set and orders nothing, so its rows have no quantity to score them; \
                 return `list-resources-with` with the same filters to get its rows, or pipe it \
                 into a find act as a bound and return that instead",
            ),
            _ => None,
        };
        if let Some(why) = unreturnable {
            errs.push(refusal(
                Some(&ret.stage),
                RefusalReason::StageNotReturnable,
                format!("stage `{}` {why}", ret.stage.as_str()),
            ));
        }
        if !declared.contains(ret.stage.as_str()) {
            errs.push(refusal(
                Some(&ret.stage),
                RefusalReason::UnknownReturnStage,
                format!("returns names undeclared stage `{}`", ret.stage.as_str()),
            ));
        }
    }

    // **A page may not be PIPED.** `[added — 2026-11-14]` The mirror of the rule above: a
    // `list-resources-with` stage may be returned and nothing else. Its output is a page, and a
    // page named as a later stage's input — a bound, a seed, or any combinator operand — looks
    // exactly like the set it samples. As a bound it narrows to an arbitrary subset while reading
    // as a narrowing; as a `difference` subtrahend it is worse, because `difference` is
    // anti-monotone: every match past the page comes back as ABSENT, under `extent: complete`.
    // Taint comes only from refusals, so nothing downstream would say so.
    //
    // Named acts, as `StageNotReturnable` is decided, and safe under version skew for the same
    // reason: an older client parses the act as `ActName::Other(..)` and under-refuses. One
    // refusal per consuming stage (`break`), for the bounded-refusal-list reason the dangling
    // reference check gives.
    for node in &c.stages {
        for up in node.upstream_names() {
            if let Some(StageNode::Act(inv)) = by_name.get(up.as_str()) {
                if matches!(inv.act, ActName::ListResourcesWith) {
                    errs.push(refusal(
                        Some(node.name()),
                        RefusalReason::StageNotPipeable,
                        format!(
                            "stage `{}` takes `{}` as an input, and a `list-resources-with` \
                             stage returns a page, which is a sample of its set and not the set; \
                             select with `find-resources-with` and pipe that, and return \
                             `list-resources-with`",
                            node.name().as_str(),
                            up.as_str()
                        ),
                    ));
                    break;
                }
            }
        }
    }

    // Per-stage checks run only when the graph is a graph — the incumbent shape of this function
    // and not a new rule. The composition- and returns-level findings above still stand beside a
    // cycle; what a cyclic plan does not additionally get is a finding per stage, because a plan
    // whose stages cannot be ordered is a plan that cannot be read.
    match topo_order(&by_name) {
        None => {
            errs.push(refusal(
                None,
                RefusalReason::Cycle,
                "the composition contains a cycle; a query DAG must be acyclic",
            ));
            (errs, None)
        }
        Some(ordered) => {
            for node in &c.stages {
                if let StageNode::Act(inv) = node {
                    check_act(inv, node.name(), &mut errs);
                }
            }
            (errs, Some(ordered))
        }
    }
}

/// The expressibility checks for one act node. Every axis is independent — a node can fail more
/// than one — so nothing short-circuits; a caller sees the whole picture.
/// `[2026-08-12]` No longer takes the `&Composition`. It needed one for exactly one reason —
/// reading the envelope's `intention` — and spec ⟨7⟩ moved that onto the node. **A per-node check
/// that cannot see the composition is the stronger shape**: it cannot accidentally let a sibling
/// stage's field satisfy this one's requirement, which is the defect the move exists to prevent.
fn check_act(inv: &ActInvocation, name: &StageName, errs: &mut Vec<PlanRefusal>) {
    // `ActName` is open (its `#[serde(untagged)] Other` variant), so an unrecognized act name
    // deserializes into `Other` rather than failing serde. That makes this caller-reachable — a
    // KNOWN variant with no declaration would be an internal inconsistency, not a caller error,
    // and the capability pass owns that case.
    //
    // Shape rather than capability, and NOT because the check reads no declaration — that test is
    // the one this file's header names as insufficient. It is shape because catching a MISSPELLED
    // act name is worth more offline than the case below is worth avoiding: a plan naming
    // `find-abuot-within` is wrong against every server that will ever exist, and telling the
    // caller so without a round trip is the whole value of `temper query --check`.
    //
    // **DECLARED REMAINDER — a shape refusal that can fire wrongly against a newer server, kept
    // deliberately. It is the COSTLIER of the two; the anchor's zero arm below is the other, and
    // said to be one rather than left implied.** `[widened from "the one" — 2026-08-12, re-review]`
    // The two are not equivalent and the difference is the whole reason both are tolerable: this
    // one refuses a plan the newer server would have ANSWERED, while the zero anchor refuses one
    // that would have returned nothing. `ActName` is open in the direction that GROWS: when an
    // eighth act joins `search_family()`, a released CLI whose binary predates it deserializes that
    // name into `Other` and refuses `unknown_act` for a plan the current server would run. Nothing
    // here can tell that case apart from a typo, because the two are textually identical — which is
    // why the detail names both readings rather than asserting the wrong one. The alternative,
    // moving it to capability, buys the rare stale-binary case at the cost of the common typo, and
    // was declined; see the design's ⟨3⟩.
    if let ActName::Other(raw) = &inv.act {
        // Named back only when short enough to be a typo; an act name has no published cap, and
        // the refusal must not return whatever the caller sent.
        let shown = if raw.len() <= MAX_ECHOED_ACT_BYTES {
            format!("`{raw}`")
        } else {
            format!("an act name of {} bytes", raw.len())
        };
        errs.push(refusal(
            Some(name),
            RefusalReason::UnknownAct,
            format!(
                "{shown} is not an act this binary knows — check the spelling, or update if your \
                 server is newer than it"
            ),
        ));
        return;
    }

    // **At most one input per RELATION.** `[added — 2026-08-14]` with the widening of `inputs` from
    // one slot to a list. The list exists so a stage can carry a seed AND a bound at once — the
    // shape a bounded walk needs — and is deliberately not a general fan-in
    // `[decided — 2026-08-14, Pete]`.
    //
    // Two seeds is refused rather than unioned: a union is `CombineOp::Union`, a stage the caller
    // declares and a reader can see in the trace with its own `produced` count. Merging them here
    // would be that same union with no stage, no tally and no disclosure.
    //
    // Shape rather than capability, and the test is the one this pass always applies: no
    // declaration is consulted. Two seeds is malformed for an act that accepts seeds and for one
    // that does not, and the kind-versus-relation question is [`super::capability`]'s.
    {
        let mut seen: Vec<StageRelation> = Vec::new();
        for input in &inv.inputs {
            let relation = input.relation();
            if seen.contains(&relation) {
                errs.push(refusal(
                    Some(name),
                    RefusalReason::DuplicateInputRelation,
                    format!(
                        "this stage carries more than one `{relation:?}` input; a stage takes at \
                         most one set per relation. Combining two sets is a `union` stage, which \
                         is declared and appears in the trace — doing it inside one act's inputs \
                         would merge them with nothing saying so"
                    ),
                ));
                break;
            }
            seen.push(relation);
        }
    }

    // What a CALLER-supplied set must be, whatever the act does with it. The upstream case has no
    // expressibility question — the kind an upstream stage produces is a declared fact, so both
    // checks below would need the registry to ask it, and neither applies: provenance is the
    // caller's responsibility (an upstream `survey` supplies it itself), and the anchor kinds are
    // accepted but never produced, so an upstream set is never anchor-kind.
    //
    // **Every caller set, not the first.** A stage may now hold two, and checking one of them would
    // be a gap that widens exactly as callers start using the second slot.
    for ids in inv.inputs.iter().filter_map(|i| match i {
        StageInput::Caller { ids, .. } => Some(ids),
        StageInput::Upstream { .. } => None,
    }) {
        // **The set's SIZE, before anything about its kind.** `[added — 2026-08-28]` A caller's
        // ids are compared against what this principal can see in order to produce the `unusable`
        // number every stage discloses, so the work is `|caller ids| × |visible ids|` and the
        // caller chooses the first factor. [`MAX_ID_SET_IDS`] carries the arithmetic.
        //
        // Shape, and legal there for the same reason the stage cap is: the ceiling is `max_items`
        // on `IdSet::ids`, so it is a fact about the CONTRACT and a client may raise it against a
        // server it does not share a binary with. It does not retire the anchor-cardinality arm
        // below, nor its capability sibling — those are about what today's fragments can take.
        if ids.ids.len() > MAX_ID_SET_IDS {
            errs.push(refusal(
                Some(name),
                RefusalReason::TooManyIds,
                format!(
                    "an id set may carry at most {MAX_ID_SET_IDS} ids; this stage supplied {}. \
                     Every id is checked against what you can see, so the set's size is the \
                     stage's cost — narrow it, or ask in more than one composition",
                    ids.ids.len()
                ),
            ));
        }

        let kind = &ids.kind;
        if *kind == IdKind::Region && ids.provenance.is_none() {
            errs.push(refusal(
                Some(name),
                RefusalReason::MissingProvenance,
                "a region set must declare whether it is cogmap- or context-anchored",
            ));
        }

        // The anchor slot's CARDINALITY, checked separately from its kind because they are
        // different complaints: the kind is accepted and the count is not.
        //
        // **Only the ZERO arm is shape, and the reason is the DIRECTION OF FAILURE — not
        // impossibility.** `[split — 2026-08-12, Pete; reason corrected — 2026-08-12, re-review]`
        // One site used to refuse `len() != 1`, conflating two claims that fail opposite ways.
        //
        // Admitting a zero anchor TODAY would drop the scope and answer a WIDER question than the
        // caller asked — a silent widening, which is a correctness problem rather than a capability
        // one, and the class this validator exists to make impossible. Refusing it costs a stale
        // client nothing: the plan it declines would have returned nothing anyway. The many case is
        // the reverse — refusing it is what costs, the moment a fragment can take the set.
        //
        // **The impossibility argument was tried first and is FALSE**, recorded so it is not
        // re-derived. It ran: an anchor has no `'{}'`/`NULL` pair, so no fragment change makes an
        // empty anchor mean something. But `RefusalReason::AnchorTakesOneId` says that about
        // TODAY's `(anchor_table, anchor_id)`, not about all fragment futures — and the very
        // widening cited to retire the many arm falsifies it, since an `anchor_ids uuid[]` would
        // give an empty anchor exactly the `'{}'` = bounded-to-nothing meaning `IdKind::Resource`
        // already carries (`query_plan.rs` binds a caller resource array unrefused at any length,
        // zero included). Under that widening BOTH arms retire. So this arm, like `UnknownAct`
        // above, can in principle fire against a widened server; what keeps it here is that its
        // wrong-firing costs an empty answer, where the many arm's costs a real one.
        //
        // Supplying SEVERAL is refused only because today's fragments take the pair, which is a
        // parameter shape — so that arm is capability, and lives in [`super::capability`] beside
        // the structurally identical `f.doc_type.len() > 1` — which was RETIRED on 2026-08-14
        // when `doc_type` stopped being a modifier, so the analogy names a check that no longer
        // exists and survives only as this comparison.
        if matches!(kind, IdKind::Cogmap | IdKind::Context) && ids.ids.is_empty() {
            errs.push(refusal(
                Some(name),
                RefusalReason::AnchorTakesOneId,
                format!(
                    "a `{kind:?}` bound must name the one thing it scopes to; this stage \
                     named none. Accepting it would silently widen your question to the \
                     unscoped one"
                ),
            ));
        }
    }

    // A negative bound term is malformed whatever the act admits — a count below zero is not a
    // narrowing this door has yet to build.
    //
    // `[corrected — 2026-08-12]` This said "counts rows", and so did the refusal it raises. That is
    // true of two of the three terms and false of the third: `BoundTerm::Regions`'s doc declares
    // it a FUNNEL WIDTH, `survey`'s only term and one with no rows to count —
    // which is precisely what `survey_declines_limit_because_its_bound_is_a_funnel_width` is built
    // on. What is true of all three is that each is a non-negative count of something
    // (`BoundTerm`'s doc: rows, rows skipped, regions), so that is what the detail now says.
    //
    // `[added — 2026-08-09]` The membership check was the only one, and `applied_terms` clamps only
    // DOWNWARD against a ceiling, so a negative value passed straight through to the statement:
    // `limit: -1` reached Postgres as `LIMIT must not be negative` and surfaced as a 500. Same
    // class as the empty-intention refusal below — a caller's error rendered as a server fault, one
    // layer below where it was decidable. Found in review.
    for (term, value) in &inv.terms {
        if *value < 0 {
            errs.push(refusal(
                Some(name),
                RefusalReason::BoundTermNotApplicable,
                format!(
                    "the `{}` bound term is a count and cannot be negative; this stage \
                     supplied {value}",
                    term_wire_name(term)
                ),
            ));
        }
    }

    // **The question's LENGTH, checked wherever the field appears.** `[added — 2026-08-28]` It is
    // not gated on the act, and that follows from where the ceiling is published rather than being
    // a separate choice: `max_length` sits on `Intention::query`, so it is a property of the FIELD
    // on the published contract, not of what any act does with the field. Gating it on the find
    // acts would leave the contract saying one thing and the door doing another.
    //
    // What it closes is work paid for and thrown away — the embedder tokenizes the whole string
    // and truncates the ENCODING to 512 tokens, so every byte past the model's window is
    // tokenized at the caller's request and discarded. [`MAX_INTENTION_QUERY_BYTES`] carries the
    // choice of number, and why the answer is a refusal rather than a truncation.
    //
    // **Bytes, not characters, and the published bound is a character count.** The divergence is
    // in the safe direction — a UTF-8 string is never fewer bytes than characters, so the contract
    // promises less than this admits and a stale client cannot refuse a plan a server would run.
    // Recorded on the field itself.
    if let Some(intention) = inv.intention.as_ref() {
        let bytes = intention.query.len();
        if bytes > MAX_INTENTION_QUERY_BYTES {
            errs.push(refusal(
                Some(name),
                RefusalReason::IntentionTooLong,
                format!(
                    "a question may carry at most {MAX_INTENTION_QUERY_BYTES} bytes; this stage \
                     supplied {bytes}. The embedder reads the first 512 tokens and discards the \
                     rest, so the excess is paid for and never used — shorten the question, or \
                     ask the parts as separate stages"
                ),
            ));
        }
    }

    // **A caller-supplied vector must be this space's shape, carrying possible values.**
    // `[added — 2026-08-28, found in review]` It was the one field on the contract with no bound of
    // any kind, and the largest: a million floats on one stage is 4 MB that validated cleanly, times
    // `MAX_STAGES`.
    //
    // Shape, and published as `max_items` on the field like its neighbours — but the refusal names
    // the SHAPE rather than a maximum, because 767 floats is exactly as wrong as 769 and a caller
    // told about a ceiling would fix the wrong end. What it replaces is worse than a bad message:
    // the vector reached pgvector, and this door redacts that dimension complaint to an opaque 500.
    //
    // `[widened — 2026-09-02]` Length was the only thing checked, so a right-length vector of
    // impossible values validated cleanly and failed later as a driver error behind the same opaque
    // 500: a NaN makes every cosine it touches unreadable, the all-zero vector's cosine is 0/0, and
    // a norm far from 1.0 is a vector for no model — the corpus's space is unit-normalized. The
    // window is many orders of magnitude wide (see the constants): a consistently scaled
    // direction is still a
    // question, and cosine reads direction only.
    if let Some(intention) = inv.intention.as_ref() {
        if let Some(embedding) = intention.embedding.as_ref() {
            if embedding.len() != MAX_EMBEDDING_DIM {
                errs.push(refusal(
                    Some(name),
                    RefusalReason::MalformedEmbedding,
                    format!(
                        "a query vector must carry exactly {MAX_EMBEDDING_DIM} floats, the \
                         dimension of the space this corpus is embedded in; this stage supplied \
                         {}. A vector of another length is not a longer question, it is a vector \
                         for a different model — omit it and the server will embed on your behalf",
                        embedding.len()
                    ),
                ));
            } else if embedding.iter().any(|v| !v.is_finite()) {
                errs.push(refusal(
                    Some(name),
                    RefusalReason::MalformedEmbedding,
                    "a query vector must carry finite floats; this stage supplied one that is NaN \
                     or infinite, and every cosine computed from such a value is one no reader can \
                     act on — omit the vector and the server will embed on your behalf"
                        .to_string(),
                ));
            } else {
                let norm = embedding.iter().map(|v| *v * *v).sum::<f32>().sqrt();
                if !(MIN_EMBEDDING_NORM..=MAX_EMBEDDING_NORM).contains(&norm) {
                    errs.push(refusal(
                        Some(name),
                        RefusalReason::MalformedEmbedding,
                        format!(
                            "a query vector must have a norm between {MIN_EMBEDDING_NORM} and \
                             {MAX_EMBEDDING_NORM}; this stage supplied {norm}. This corpus's space \
                             is unit-normalized, so a vector this far from it is not a question — \
                             the all-zero vector has no direction at all, and one scaled absurdly \
                             overflows the arithmetic the distance computation runs in — omit it \
                             and the server will embed on your behalf"
                        ),
                    ));
                }
            }
        }
    }

    // Every find act refuses without a threaded intention. For `find-about-*` the reason is that
    // the server does not supply the QUESTION on the caller's behalf — "no question was asked" and
    // "the question could not be embedded" stay distinct. `find-exact` needs the intention for a
    // different reason: its query TEXT is `query_find_exact`'s `p_query`, and there is nowhere else
    // to get it.
    //
    // `[corrected — 2026-08-12]` This said the server "does not embed on the caller's behalf",
    // which is false in the other direction: the server DOES embed, which is why
    // `RefusalReason::EmbeddingUnavailable` exists for its failed attempt
    // (`RefusalReason::MissingIntention`: *"It does not fire for a missing embedding — the server
    // computes one, because API callers structurally cannot"*) and why the
    // `[widened — 2026-08-09]` note further down this same block describes `compile` reading a
    // `None` as "the server tried and failed". What it will not supply is the question itself.
    //
    // `[widened at beat D — 2026-08-08]` `FindExact` was missing here, which was invisible while
    // the find acts were `NotSeparablyReachable` and became a real defect the moment the compiler
    // could emit them: `validate` returned Ok and `compile` returned Err(MissingIntention) for the
    // same plan. That is precisely the validator/emitter disagreement `CALLABLE_FRAGMENTS` was
    // reshaped into a shared map to make impossible, reappearing on a different axis — the map
    // makes the two agree about WHICH ACTS are reachable, and nothing was making them agree about
    // WHAT EACH ACT REQUIRES.
    //
    // Shape rather than capability, and NOT because the check happens to read no declaration —
    // that test is the one the header at the top of this file names as insufficient. The argument
    // is about published meaning: a find act's need for a question is part of what the act IS on
    // the contract, not something this server has yet to build. `find-exact`'s query text becomes
    // `p_query` and has no other source, and the `find-about-*` acts refuse rather than let the
    // server invent the question. No server builds its way out of either.
    if matches!(
        inv.act,
        ActName::FindExact
            | ActName::FindAboutAnywhere
            | ActName::FindAboutWithin
            | ActName::Survey
    ) {
        // `[widened — 2026-08-09]` An empty or whitespace-only query is the SAME omission as an
        // absent intention, and leaving it out here sent it somewhere false: the server-side embed
        // declines to embed nothing, `compile` reads the resulting `None` as "the server tried and
        // failed", and the caller was told `embedding_unavailable` — a server fault, for a question
        // they never asked. The server never attempted anything. Found in review.
        //
        // `[2026-08-13]` The function that arm named, `resolve_embedding`, is gone; its successor
        // is `temper-services`' `text_to_embed`, which holds the same arm. Deliberately BOTH: this
        // pass is what makes it structural — under `prepare` an empty question never reaches an
        // embed at all — and that one is the contract of a function this crate cannot see.
        //
        // `[2026-08-12]` Reads THIS STAGE's intention, not the composition's — spec ⟨7⟩ moved the
        // field onto `ActInvocation`. The check was already per-invocation and already attached its
        // refusal to `name`, so the move is one field access; what changes is that a sibling stage's
        // intention no longer satisfies this one. That is the point: two find stages may now ask
        // different questions, and each must bring its own.
        //
        // `[added — 2026-08-16]` `Survey` joins the intention-required list. Without a query,
        // survey collapses into `cogmap_read(shape)` / `context_read(shape)`, which already serve
        // pure orientation. Survey's distinct value is query-relevance within a scope's region
        // structure: "what does this scope know *about X*?" The within-region ranking is by
        // `query_cos` (the resource's embedding similarity to the query), which is meaningless
        // without a query. The error message says "this act" rather than "this find act" because
        // survey is not a find act.
        let is_survey = matches!(inv.act, ActName::Survey);
        let missing = match inv.intention.as_ref() {
            None => Some(if is_survey {
                "this survey act carries no intention, and survey needs a question"
            } else {
                "this find act carries no intention, and a find act needs a question"
            }),
            Some(i) if i.query.trim().is_empty() => Some(if is_survey {
                "this survey act's intention carries no question; its query text is empty"
            } else {
                "this find act's intention carries no question; its query text is empty"
            }),
            Some(_) => None,
        };
        if let Some(detail) = missing {
            errs.push(refusal(Some(name), RefusalReason::MissingIntention, detail));
        }
    }

    // **`find-about-within` needs the set it searches inside.** Without an input in the `bound`
    // relation the compiler binds the unbounded branch, and the stage runs as
    // `find-about-anywhere`'s draw over everything the caller can see while reporting `answered`
    // and `complete` for the scoped question the caller named. Refused rather than run and
    // disclosed `[ruled — 2026-12-12, Pete]`: `find-about-anywhere` is the exact unbounded
    // equivalent, so the caller's repair is a rename or a bound, and the detail names both.
    //
    // Shape on the argument the intention check above makes: the bound is part of what the act IS
    // on the published contract (the variant's description states the rule), not something a
    // server has yet to build, so no newer server would run this plan. Named act, not a
    // declaration lookup — an older client parses an act it does not know as `ActName::Other`, and
    // matches nothing here.
    //
    // A `seed` input does not count: it grows from a set, it does not narrow to one, and whether
    // this act accepts seeds at all is the capability pass's question.
    if matches!(inv.act, ActName::FindAboutWithin)
        && !inv
            .inputs
            .iter()
            .any(|i| i.relation() == StageRelation::Bound)
    {
        errs.push(refusal(
            Some(name),
            RefusalReason::MissingBound,
            "this `find-about-within` stage carries no bound, and the act searches inside a set; \
             without one it would search everything you can see. Name `find-about-anywhere` to \
             ask without a bound, or add a bound input — caller ids, or an upstream stage — to \
             search inside",
        ));
    }

    // **The narrowing LISTS: a cap on how many values, and no repeats where the vocabulary is
    // closed.** `[added — 2026-08-28, found in review]`
    //
    // These are the fields that cost nothing per candidate — `ResourceFilter::facets`' own doc says
    // so: *"`tags` and `doc_type` do NOT have this shape — array containment and `= ANY` are single
    // operations whatever their length"* — and costing nothing is exactly why nothing capped them.
    // What they cost is BODY, which is a bound this door owes just the same. `MAX_FILTER_VALUES`
    // carries the number and why it is tighter than the per-candidate caps.
    //
    // Shape rather than capability, on the same test as the id-set cap: each ceiling is `max_items`
    // on the field it bounds, published on both doors, so it is a contract fact a client may raise
    // against a server it does not share a binary with.
    //
    // ONE site for the reason rather than three, so the three fields cannot drift into three
    // different numbers, and so the seam guard's count stays honest about how many judgments were
    // made here — one.
    {
        let lists: [(&str, usize); 3] = [
            (
                "resource_filter.doc_type",
                inv.resource_filter.as_ref().map_or(0, |f| f.doc_type.len()),
            ),
            (
                "resource_filter.tags",
                inv.resource_filter.as_ref().map_or(0, |f| f.tags.len()),
            ),
            (
                "edge_filter.labels",
                inv.edge_filter.as_ref().map_or(0, |f| f.labels.len()),
            ),
        ];
        for (field, len) in lists {
            if len > MAX_FILTER_VALUES {
                errs.push(refusal(
                    Some(name),
                    RefusalReason::TooManyFilterValues,
                    format!(
                        "`{field}` may carry at most {MAX_FILTER_VALUES} values; this stage \
                         supplied {len}. A narrowing that names that many is not narrowing"
                    ),
                ));
            }
        }
    }

    // **`edge_kinds` is a closed enum carried as a list**, so a repeat walks the same edge kind
    // twice and changes nothing — the same defect as a repeated section in `with`, and refused for
    // the same reason. Without it the one bounded vocabulary on `EdgeFilter` is still an unbounded
    // field. WHICH kinds an act admits stays capability's question; this is only about repeats.
    if let Some(f) = &inv.edge_filter {
        // `Vec` rather than a set: `EdgeKind` is not `Ord`, and the list is capped by its own
        // vocabulary the moment repeats are refused — so the quadratic scan is over at most
        // `|EdgeKind|` entries before the first refusal fires.
        let mut kinds_once: Vec<&crate::types::graph::EdgeKind> = Vec::new();
        for kind in &f.edge_kinds {
            if kinds_once.contains(&kind) {
                errs.push(refusal(
                    Some(name),
                    RefusalReason::DuplicateSetMember,
                    format!(
                        "`edge_filter.edge_kinds` names `{}` more than once; walking an edge kind \
                         twice walks it once",
                        wire_name(kind)
                    ),
                ));
                break;
            }
            kinds_once.push(kind);
        }
    }

    // Property predicates: non-empty key, non-empty `contains`. Both are about the predicate as
    // written — whether this door APPLIES predicates at all is the capability pass's question.
    //
    // **It reads all three sources, and until 2026-08-15 it read only the first.**
    // `[fixed — 2026-08-15, surfaced by the resource half]` The loop was `for p in &inv.properties`,
    // written when that was the only place a predicate could sit. `EdgeFilter::properties` shipped
    // on 2026-08-15 and was never reached by it, so an empty key or an empty `contains` inside a
    // container passed the shape pass entirely and compiled — to `property_key = ''`, or to an
    // `EXISTS` over an empty array. Both narrow to nothing silently, which is the exact
    // substitution both refusals exist to prevent.
    //
    // The resource half is what surfaced it: with two containers and a refused tombstone, checking
    // only `inv.properties` would leave `EmptyPropertyKey` and `EmptyContains` firing **only where
    // no predicate applies** — live-looking refusals that can never reach a predicate that does
    // anything.
    //
    // The tombstone is still checked, under this contract's established rule that a caller sees
    // every refusal at once (`capability.rs`, the `Other(_)` arm's note) — so a malformed predicate
    // in the wrong place is told both things rather than one at a time. Applying that rule here, not
    // making a new one.
    // **Each source names ITSELF in the refusal** `[2026-08-15, found in review]`. With one source
    // a bare "a property predicate needs a key" identified the field by elimination; with three it
    // does not, and a caller with a malformed predicate in two containers on one stage would get
    // two byte-identical refusals and no way to tell which to fix. That is the same *a refusal must
    // say WHERE* rule this change applies to the tombstone redirect, one layer down — and the layer
    // where it is easiest to leave unapplied, because the refusal still fires and still reads fine.
    //
    // **One refusal per source and kind, never one per predicate, and no key in the detail.** The
    // predicate COUNT is capped in capability, after this pass, so per-predicate refusals let a
    // body of empty predicates become a refusal list several times its size; and echoing the key
    // returned whatever the caller sent. The detail names the source, how many, and the first.
    for (field, preds) in predicate_sources(inv) {
        let keyless: Vec<usize> = (0..preds.len())
            .filter(|&i| preds[i].key.is_empty())
            .collect();
        if let Some(first) = keyless.first() {
            errs.push(refusal(
                Some(name),
                RefusalReason::EmptyPropertyKey,
                format!(
                    "a property predicate needs a key; {} in `{field}` have none, the first \
                     `{field}[{first}]`",
                    keyless.len()
                ),
            ));
        }
        let empty: Vec<usize> = (0..preds.len())
            .filter(
                |&i| matches!(&preds[i].op, PropertyOp::Contains { values } if values.is_empty()),
            )
            .collect();
        if let Some(first) = empty.first() {
            errs.push(refusal(
                Some(name),
                RefusalReason::EmptyContains,
                format!(
                    "`contains` with no values narrows nothing; {} in `{field}` carry an empty \
                     list, the first `{field}[{first}]`",
                    empty.len()
                ),
            ));
        }
    }

    // **A predicate on a column**, in either container. `RESOURCE_COLUMN_FIELDS` and
    // `EDGE_COLUMN_FIELDS` name the fields and why only they are refused. Every operator is
    // refused, since each reads property rows only. Shape, not capability: no server could answer
    // it, and so `--check` refuses it too. One refusal per field per container per stage, never per
    // predicate, and the key echoed is the list's own spelling. One site for both containers, so a
    // caller's repair reads the same way whichever filter the predicate sat in.
    let containers: [ColumnCheck<'_>; 2] = [
        (
            "resource_filter.properties",
            inv.resource_filter
                .as_ref()
                .map_or(&[][..], |f| &f.properties),
            RESOURCE_COLUMN_FIELDS,
        ),
        (
            "edge_filter.properties",
            inv.edge_filter.as_ref().map_or(&[][..], |f| &f.properties),
            EDGE_COLUMN_FIELDS,
        ),
    ];
    for (container, preds, columns) in containers {
        for (field, lives) in columns {
            let named: Vec<usize> = (0..preds.len())
                .filter(|&i| preds[i].key == *field)
                .collect();
            if let Some(first) = named.first() {
                errs.push(refusal(
                    Some(name),
                    RefusalReason::ColumnNotAProperty,
                    format!(
                        "`{field}` is read as a property here, but it is {lives}. A property \
                         predicate reads only property rows, so it would match nothing; {} in \
                         `{container}` name it, the first `{container}[{first}]`",
                        named.len()
                    ),
                ));
            }
        }
    }

    // **A range end the store cannot hold.** `earliest_storable_timestamp` says why only the lower
    // bound is checked. Shape, not capability: the bound is the store's type, the same on every
    // server, and so `--check` refuses it too. One refusal per end, naming it.
    if let Some(f) = &inv.resource_filter {
        let earliest = earliest_storable_timestamp();
        for (field, range) in [("created", &f.created), ("updated", &f.updated)] {
            let Some(r) = range.as_ref().map(TimeRange::at_store_precision) else {
                continue;
            };
            for (end, t) in [("from", r.from), ("until", r.until)] {
                if let Some(t) = t.filter(|t| *t < earliest) {
                    errs.push(refusal(
                        Some(name),
                        RefusalReason::TimestampOutOfRange,
                        format!(
                            "`resource_filter.{field}.{end}` is {}, earlier than {}, the earliest \
                             instant a resource timestamp can be stored at",
                            t.to_rfc3339(),
                            earliest.to_rfc3339()
                        ),
                    ));
                }
            }
        }
    }

    // **An inverted time range.** `from` is inclusive and `until` exclusive, so a range whose
    // `from` is not before its `until` holds no timestamp and could only answer empty. Shape, not
    // capability: no server could answer it, and so `--check` refuses it too. One refusal per
    // range, naming it.
    if let Some(f) = &inv.resource_filter {
        for (field, range) in [("created", &f.created), ("updated", &f.updated)] {
            if let Some(TimeRange {
                from: Some(from),
                until: Some(until),
            }) = range.as_ref().map(TimeRange::at_store_precision)
            {
                if from < until {
                    continue;
                }
                errs.push(refusal(
                    Some(name),
                    RefusalReason::InvertedRange,
                    format!(
                        "`resource_filter.{field}` runs from {} to {}, and `from` must be before \
                         `until`: `from` is inclusive and `until` exclusive, so no timestamp lies \
                         in this range",
                        from.to_rfc3339(),
                        until.to_rfc3339()
                    ),
                ));
            }
        }
    }

    // **Each predicate value's SIZE.** The probe cap in capability counts values and charges one
    // per value however large, so this is the only bound on the bytes a predicate binds into SQL.
    // One refusal per predicate, not per value, so the refusal list cannot grow with the number of
    // oversized values. The detail names neither the value nor the key: a refusal must not hand
    // back an oversized payload.
    // Too large is either measure: bytes, or nested nodes (`MAX_PROPERTY_VALUE_NODES` says why a
    // comparison's cost needs the second). One refusal per source, counted, never one per
    // predicate: a value over the node cap is ~130 bytes, so a refusal each would make a body of
    // them into a larger refusal list.
    let mut by_source: Vec<(&'static str, usize, usize, usize, usize)> = Vec::new();
    for (source, index, sizes) in predicate_value_sizes(inv) {
        let over: Vec<&ValueSize> = sizes
            .iter()
            .filter(|s| s.bytes > MAX_PROPERTY_VALUE_BYTES || s.nodes > MAX_PROPERTY_VALUE_NODES)
            .collect();
        if over.is_empty() {
            continue;
        }
        let bytes = over.iter().map(|s| s.bytes).max().unwrap_or(0);
        let nodes = over.iter().map(|s| s.nodes).max().unwrap_or(0);
        match by_source.iter_mut().find(|e| e.0 == source) {
            Some(e) => {
                e.2 += 1;
                e.3 = e.3.max(bytes);
                e.4 = e.4.max(nodes);
            }
            None => by_source.push((source, index, 1, bytes, nodes)),
        }
    }
    for (source, first, count, bytes, nodes) in by_source {
        errs.push(refusal(
            Some(name),
            RefusalReason::PropertyValueTooLarge,
            format!(
                "a property value may be at most {MAX_PROPERTY_VALUE_BYTES} bytes and \
                 {MAX_PROPERTY_VALUE_NODES} nested elements; {count} in `{source}` exceed it, the \
                 first `{source}[{first}]`, the largest {bytes} bytes and {nodes} elements"
            ),
        ));
    }

    // **Each narrowing string's LENGTH.** The count caps bound how many labels, tags, keys and
    // names a stage carries, never how long each is, so a plan inside every count cap could still
    // exceed the body limit and meet a bare 413. One refusal per field, naming the field and the
    // limit, never the string. `MAX_FILTER_STRING_BYTES` carries the measurement.
    for (field, limit, strings) in filter_strings(inv) {
        let over: Vec<usize> = strings
            .into_iter()
            .map(json_string_bytes)
            .filter(|&n| n > limit)
            .collect();
        if let Some(longest) = over.iter().max() {
            errs.push(refusal(
                Some(name),
                RefusalReason::FilterStringTooLong,
                format!(
                    "each `{field}` string may be at most {limit} bytes; this stage supplied {} \
                     over it, the longest {longest} bytes",
                    over.len()
                ),
            ));
        }
    }
}

/// Every property-predicate value on a stage, as (wire path, the size of each value): every
/// `contains` value and `compare` bound in compact JSON bytes, and each facet value in bytes.
///
/// A facet is a `kb_properties` predicate too, so its value is bounded and budgeted with the
/// others. It is measured as the escaped string inside its quotes, as the wire carries it.
fn predicate_value_sizes(inv: &ActInvocation) -> Vec<(&'static str, usize, Vec<ValueSize>)> {
    let mut out: Vec<(&'static str, usize, Vec<ValueSize>)> = Vec::new();
    for (field, preds) in predicate_sources(inv) {
        for (i, p) in preds.iter().enumerate() {
            let sizes: Vec<ValueSize> =
                p.op.values()
                    .iter()
                    .map(|v| ValueSize {
                        bytes: property_value_bytes(v),
                        nodes: property_value_nodes(v),
                    })
                    .collect();
            if !sizes.is_empty() {
                out.push((field, i, sizes));
            }
        }
    }
    if let Some(f) = &inv.resource_filter {
        for (i, facet) in f.facets.iter().enumerate() {
            out.push((
                "resource_filter.facets",
                i,
                vec![ValueSize {
                    bytes: json_string_bytes(&facet.value),
                    nodes: 0,
                }],
            ));
        }
    }
    out
}

/// One predicate value's two sizes: its wire bytes, and its nested nodes.
struct ValueSize {
    bytes: usize,
    nodes: usize,
}

/// Every free-text narrowing string on a stage, as (wire field, its byte limit, each length).
///
/// The fields whose lengths are bounded elsewhere are absent: a stage name (`StageName`, 63), a
/// question (`MAX_INTENTION_QUERY_BYTES`), and a facet value (a predicate value, above).
fn filter_strings(inv: &ActInvocation) -> Vec<(&'static str, usize, Vec<&str>)> {
    fn names(xs: &[String]) -> Vec<&str> {
        xs.iter().map(String::as_str).collect()
    }
    fn keys(ps: &[PropertyPredicate]) -> Vec<&str> {
        ps.iter().map(|p| p.key.as_str()).collect()
    }
    fn one(x: &Option<String>) -> Vec<&str> {
        x.iter().map(String::as_str).collect()
    }
    let mut out = vec![(
        "properties[].key",
        MAX_FILTER_STRING_BYTES,
        keys(&inv.properties),
    )];
    if let Some(f) = &inv.resource_filter {
        out.extend([
            (
                "resource_filter.doc_type",
                MAX_FILTER_STRING_BYTES,
                names(&f.doc_type),
            ),
            (
                "resource_filter.tags",
                MAX_FILTER_STRING_BYTES,
                names(&f.tags),
            ),
            (
                "resource_filter.facets[].key",
                MAX_FILTER_STRING_BYTES,
                f.facets.iter().map(|x| x.key.as_str()).collect(),
            ),
            (
                "resource_filter.properties[].key",
                MAX_FILTER_STRING_BYTES,
                keys(&f.properties),
            ),
            (
                "resource_filter.stage",
                MAX_FILTER_STRING_BYTES,
                one(&f.stage),
            ),
            (
                "resource_filter.status",
                MAX_FILTER_STRING_BYTES,
                one(&f.status),
            ),
            (
                "resource_filter.owner",
                MAX_FILTER_STRING_BYTES,
                one(&f.owner),
            ),
            (
                "resource_filter.title_contains",
                MAX_TITLE_CONTAINS_BYTES,
                one(&f.title_contains),
            ),
        ]);
    }
    if let Some(f) = &inv.edge_filter {
        out.extend([
            (
                "edge_filter.labels",
                MAX_FILTER_STRING_BYTES,
                names(&f.labels),
            ),
            (
                "edge_filter.properties[].key",
                MAX_FILTER_STRING_BYTES,
                keys(&f.properties),
            ),
        ]);
    }
    out
}

/// A stage's caller text at the most expansive per-character escaping encoder
/// (`worst_case_string_bytes`): every narrowing string, facet value, predicate value and its
/// question. Predicate values go through `worst_case_value_bytes`, which also widens their numbers,
/// since a float or an integer past 64 bits is not encoder-invariant. The rest of a plan — ids,
/// stage names, closed vocabularies, integer bounds — encodes the same under every such encoder,
/// so this is all one can inflate.
fn caller_text_bytes(inv: &ActInvocation) -> usize {
    let strings: usize = filter_strings(inv)
        .iter()
        .flat_map(|(_, _, xs)| xs.iter())
        .map(|s| worst_case_string_bytes(s))
        .sum();
    let facets: usize = inv
        .resource_filter
        .iter()
        .flat_map(|f| &f.facets)
        .map(|f| worst_case_string_bytes(&f.value))
        .sum();
    let values: usize = predicate_sources(inv)
        .iter()
        .flat_map(|(_, preds)| preds.iter())
        .flat_map(|p| p.op.values())
        .map(worst_case_value_bytes)
        .sum();
    let question = inv
        .intention
        .as_ref()
        .map_or(0, |i| worst_case_string_bytes(&i.query));
    let asks: usize = inv.artifact_filter.iter().map(ask_text_bytes).sum();
    strings + facets + values + question + asks
}

/// One artifact ask's caller text, counted as [`caller_text_bytes`] counts the rest: each path
/// segment and each `intent` and `shape_states` term at [`worst_case_string_bytes`], and each value
/// at [`worst_case_value_bytes`]. Its shape id and operator names encode the same under every
/// encoder.
fn ask_text_bytes(ask: &ArtifactAsk) -> usize {
    let segments: usize = ask
        .predicates
        .iter()
        .flat_map(|p| &p.path)
        .map(|segment| worst_case_string_bytes(segment))
        .sum();
    let terms: usize = ask
        .intent
        .iter()
        .chain(&ask.shape_states)
        .map(|term| worst_case_string_bytes(term))
        .sum();
    let values: usize = ask
        .predicates
        .iter()
        .flat_map(|p| p.op.values())
        .map(worst_case_value_bytes)
        .sum();
    segments + terms + values
}

/// One container the column check reads: its wire name, its predicates, and the column fields it
/// refuses with where each is reached instead.
type ColumnCheck<'a> = (
    &'static str,
    &'a [PropertyPredicate],
    &'static [(&'static str, &'static str)],
);

/// The three places a property predicate can sit on a stage, each named as the wire names it.
fn predicate_sources(inv: &ActInvocation) -> [(&'static str, &[PropertyPredicate]); 3] {
    [
        ("properties", &inv.properties),
        (
            "resource_filter.properties",
            inv.resource_filter
                .as_ref()
                .map_or(&[][..], |f| &f.properties),
        ),
        (
            "edge_filter.properties",
            inv.edge_filter.as_ref().map_or(&[][..], |f| &f.properties),
        ),
    ]
}
