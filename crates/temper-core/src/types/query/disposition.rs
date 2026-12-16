//! How a stage resolved, and what a refusal says.
//!
//! Both public types here are named away from an incumbent that holds the obvious name, and the
//! divergence is deliberate (design §5.1). [`StageDisposition`] is not
//! [`crate::types::invocation::Disposition`], which is an *invocation*'s terminal outcome
//! (`completed`/`failed`/`abandoned`). [`ActRefusal`] is not `temper_principal::Refusal`, which is
//! the *admission* refusal riding the 403 — this type inherits that doctrine's disclosure-depth
//! rule without replacing the type, since an act declining a well-formed question is a different
//! event from a principal being denied admission. Whether the two should eventually compose is
//! recorded as open in design §5.1, not settled here.

use serde::{Deserialize, Serialize};

/// How a single stage resolved. CLOSED — adding a variant is a breaking change (design §6.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "web-api", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "typescript", ts(export, export_to = "query.ts"))]
#[cfg_attr(feature = "mcp", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum StageDisposition {
    /// Rows returned.
    Answered,
    /// Honest zero — the question was asked and nothing matched.
    Empty,
    /// Material exists; the asker's standing does not admit disclosure at this depth.
    ///
    /// **Only safe where existence is ALREADY licensed** — a region the asker can read containing
    /// a node they cannot. It is a statement that something is there, so it discloses existence by
    /// construction.
    ///
    /// **Never safe for a caller-supplied id.** An id the caller named and cannot see contributes
    /// as an honest [`StageDisposition::Empty`], never as a withholding: the alternative is a
    /// single-probe existence oracle. Same doctrine as `CONTEXT_REFUSAL`'s byte-identical
    /// `NotFound` and the audit gate's denial arms — see decision
    /// `019fcd13-4e65-7213-ac6f-20c3c8ccfce1`.
    Withheld,
    /// The act declined a well-formed question.
    Refused,
}

/// Why an act refused. A typed variant so every door renders the same value; how a door
/// TRANSPORTS it (HTTP status, MCP error code) stays a door concern.
///
/// OPEN vocabulary, deliberately — design §6.1 settled openness for the `act` discriminator and
/// for `disposition` but never ruled on refusals, and v0 first shipped this closed by default.
/// Corrected by decision `019fcd13-4e65-7213-ac6f-20c3c8ccfce1`: the growth this contract wants
/// includes new ways to decline, so a closed enum would make every future reason a breaking
/// change. Contrast [`StageDisposition`], which stays closed on purpose — four dispositions,
/// matched exhaustively.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "web-api", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "typescript", ts(export, export_to = "query.ts"))]
#[cfg_attr(feature = "mcp", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum RefusalReason {
    /// The act does not accept bounds of the supplied `IdKind`.
    UnsupportedBoundKind,
    /// A cogmap or context bound arrived carrying anything other than exactly one id.
    ///
    /// **Distinct from [`RefusalReason::UnsupportedBoundKind`] on purpose, and the distinction is
    /// the whole reason this variant exists.** The kind IS accepted — reporting "this act does not
    /// narrow on that kind of id" would teach the caller the wrong lesson (*stop sending cogmap
    /// bounds*) when the right one is *send one*. `RefusalReason` is OPEN precisely so a reason that
    /// says the true thing can be added without breaking a client.
    ///
    /// The constraint is the fragments': a resource bound is a `uuid[]`, but a cogmap or context
    /// bound is served by an `(anchor_table, anchor_id)` PAIR, which holds one id. Spec §9 names the
    /// mismatch — *"an `IdSet` holds N ids; an anchor slot holds one"* — as an open cardinality gap,
    /// and refusing is the honest response to it. Silently anchoring on the first element would
    /// answer a different question than the one asked and look like a successful narrowing.
    ///
    /// **Zero refuses too, and is not "unbounded".** For a resource array the fragments distinguish
    /// `'{}'` (bounded to nothing) from `NULL` (unbounded); an anchor has no such pair, so an empty
    /// anchor set is a caller who asked to scope and named nothing. Admitting it would drop the
    /// scope and answer the unscoped question.
    ///
    /// `[moved from the compiler — 2026-08-09, Pete]` The compiler used to raise this as an `Err`
    /// that aborted the whole composition, costing every innocent stage beside it. It is a STATIC
    /// property of the plan, so it belongs here, in the 400 with every other refusal at once.
    AnchorTakesOneId,
    /// The act does not accept seeds of the supplied `IdKind`.
    UnsupportedSeedKind,
    /// A region set arrived without the `provenance` its kind requires.
    MissingProvenance,
    /// The act is declared but not built (`build_state` is not `served` or `fused`).
    NotImplemented,
    /// A find stage with no threaded intention — no QUESTION, not no vector. Explicitly NOT a
    /// silent substitution.
    ///
    /// The distinction is load-bearing and easy to lose. This fires when the composition supplied
    /// no query text at all, which `find-exact` cannot work around: its text becomes `p_query` and
    /// there is nowhere else to source it. It does **not** fire for a missing embedding — the
    /// server computes one, because API callers structurally cannot, and a failed attempt is
    /// [`RefusalReason::EmbeddingUnavailable`] instead.
    MissingIntention,
    /// `ReturnSpec.with` named a hydration section this door does not offer.
    ///
    /// A refusal rather than a parse error on purpose. The section vocabulary is shared with
    /// `show` and `list`, so `body` and `edges` are real words that deserialize cleanly — they are
    /// simply not what `/api/query` hydrates, and saying so (with a pointer to the door that does)
    /// is worth more than a deserializer's "unknown variant". It also keeps the promise that every
    /// refusal comes back at once: serde failures short-circuit before validation runs.
    SectionNotAvailable,
    // `[deleted — 2026-08-15]` **`UnknownFilterValue` was here, and it is gone with the last
    // thing that could raise it.** By the time it went it had exactly one site — an unrecognized
    // `PropertySubject`, the tag that disambiguated a property predicate floating free on the
    // invocation. Both halves have containers now, so the tag is deleted and no path anywhere
    // produces this reason.
    //
    // **Removed rather than left in place.** A wire variant nothing can emit is a refusal a caller
    // can write handling for and never see, and no test pins "every variant is raised somewhere",
    // so it would have gone dead silently. Its own doc had already been corrected once
    // (`[ADJ-10 — 2026-08-10]`) for describing three things it did not cover.
    //
    // **The skew consequence is BENIGN, and this note first said the opposite**
    // `[corrected — 2026-08-15, found in review]`. It read: *"This enum is CLOSED and clients
    // deserialize it, so a client built AFTER this change talking to a server built BEFORE it
    // cannot parse `unknown_filter_value` … a Rust client fails the parse."*
    //
    // **This enum is not closed.** `Other(String)` below is `#[serde(untagged)]` and exists for
    // precisely this case — *"a reason from a producer newer than this consumer"* — and the
    // direction runs both ways: an OLDER producer's retired reason lands in `Other` just as a newer
    // one does. So `unknown_filter_value` from a not-yet-deployed server deserializes cleanly,
    // `is_known` answers `false`, and the caller degrades instead of losing the response. Asserted
    // rather than argued, by `deleted_reason_skew` at the foot of this file.
    //
    // Recorded rather than quietly deleted, because the wrong version is the dangerous kind: a
    // confident hazard claim gets cited later to justify a removal that genuinely WOULD break a
    // parse — and the thing that makes removal safe here is a property of this type that the false
    // note obscured.
    /// A filter slot the act does not admit (`ResourceFilter` on an edge-only act, or the
    /// reverse). Declined, never ignored.
    FilterNotApplicable,
    /// A bound term was supplied to an act for which that frame of reference does not exist —
    /// e.g. `limit` (rows) handed to `survey`, whose bound is a funnel width. The term is never
    /// reinterpreted to fit; it is declined. Raised STATICALLY, at plan validation against the
    /// generated schemas, so an inapplicable bound is a property of the plan rather than a
    /// runtime surprise.
    BoundTermNotApplicable,
    /// An `order` was supplied to an act that does not let the caller choose its direction
    /// (`ActDeclaration::accepts_order` is `false`). Declined, never ignored, by the rule
    /// `bound_term_not_applicable` follows: an act-level parameter the act does not admit.
    OrderNotApplicable,
    /// The act is declared and built, but its mechanic is not reachable from THIS surface — the
    /// compiler emits no fragment for its `served_by` function yet. Spec §7's own wording for the
    /// distinction `BuildState` cannot draw: existence versus reachability-from-this-surface.
    ///
    /// The live instance before beat D was the three `find` acts: `BuildState::Served` with their
    /// own SQL functions (`search_exact` / `search_wide`), which the beat-C compiler did not emit.
    /// `NotImplemented` would have been false about them (they are served); this variant is the
    /// honest one. Beat D deleted the refusal for them by giving the compiler their fragments.
    ///
    /// The live instances are `substantiate` and `survey` — the first `Served`, the second
    /// `Fused`, both with mechanics the compiler emits no fragment for. **The rule keys on the
    /// callable-fragment set and never on `build_state`, and `substantiate` is what holds that**:
    /// it is `Served` and unreachable, so a rule reading the discriminant would admit an act this
    /// surface cannot emit.
    ///
    /// `[corrected — 2026-08-15, found while adding `SubtrahendRefused`]` This named a trio —
    /// *"`substantiate`, `follow-from` and `survey` … all three with mechanics the compiler emits
    /// no fragment for"* — and **`follow-from` had not belonged to it since 2026-08-14**, when
    /// `query_follow_from` entered `CALLABLE_FRAGMENTS` and `registry.rs` moved the act from
    /// `Absent` to `Serves` at CLI and API on exactly that condition. So one edit updated the
    /// declaration and left the doc describing the world before it.
    ///
    /// Worth correcting rather than tidying, because **this doc comment is a published schema
    /// description** (`tests/fixtures/query/refusal.schema.json`, and `RefusalReason` in
    /// temper-ui's generated `query.ts`) — the same reason [`super::composition::Intention`]'s
    /// header gives for repairing its own stale sentence in place. The `Fused`-half argument that
    /// hung off the trio is dropped with it: it observed that the discriminant *happened* to agree
    /// about a pair, which was a coincidence of the corpus and is not one now.
    NotSeparablyReachable,
    /// **The one refusal that is not static.** A `find-about-*` stage needed a query embedding,
    /// the server had to compute it because the caller could not, and the attempt failed — an
    /// error, a panic, or the query-embed budget expiring.
    ///
    /// It is a refusal rather than an empty because the stage holds a well-formed question it
    /// cannot answer; returning `empty` would hand back a list that reads like an answer. It is
    /// also the reason every OTHER refusal here can be reported as a 400 before anything runs:
    /// this is the only one that can appear mid-flight, and it is what gives a runtime refusal a
    /// referent at all. `[decided — 2026-08-08, Pete]`
    EmbeddingUnavailable,

    /// A `difference` stage whose SUBTRAHEND — or anything upstream of it — refused, so what to
    /// subtract is not known. `[added — 2026-08-15]`
    ///
    /// **The only refusal a stage inherits rather than raises**, and the reason it has to exist is
    /// that the contract's standing rule inverts here. Every other consumer of a refused stage
    /// takes it as an EMPTY set and is bounded to nothing — safe, because every other consumer is
    /// MONOTONE: less input, less output. `EXCEPT` is anti-monotone in its right arm. An empty
    /// subtrahend subtracts nothing and hands back the minuend IN FULL, which is the maximal
    /// answer produced by a failure, and it is indistinguishable from a successful one.
    ///
    /// That is exactly what [`StageDisposition::Refused`]'s own rule forbids — *"a stage that
    /// depends on a refused one answers over nothing rather than over everything"* — so the stage
    /// refuses and its own CTE is empty, at which point the ordinary rule governs everything
    /// downstream of it again.
    ///
    /// **Transitive, and that is not caution.** A refusal one hop ABOVE the subtrahend never
    /// reaches the subtrahend's own disposition: a union with one refused arm answers with its
    /// surviving arm, which is less than the truth, so the difference subtracts less than it should
    /// and over-returns — silently, since nothing anywhere reports a problem. A check reading only
    /// the subtrahend's own refusal would pass that straight through.
    ///
    /// It does **not** fire for a refused MINUEND. `∅ − B` is `∅`, the ordinary bounded-to-nothing
    /// outcome, and refusing there would report a refusal for a stage that gave the honest answer.
    SubtrahendRefused,

    // ── Expressibility. Promoted from `Other(_)` strings with the door `[2026-08-12]` ───────────
    //
    // These were kebab-case strings the server emitted and its own `is_known` answered `false`
    // to. Nothing consumed them, because there was no door — so the spelling change from
    // `dangling-reference` to `dangling_reference` cost nothing here and would have been a
    // breaking change to a published 400 body a week later.
    /// The composition declares no stages, so it asks nothing.
    NoStages,
    /// The composition declares more stages than the contract admits.
    ///
    /// `[added — 2026-08-26]` The counterpart to [`RefusalReason::NoStages`]: a plan has a floor
    /// and now a ceiling, and the ceiling is
    /// [`Composition::stages`](super::composition::Composition::stages)' published `max_items`.
    /// Every declared stage is executed whether or not `returns` names it, so the stage count is
    /// what a composition costs — the bound makes that cost legible up front instead of a caller
    /// discovering it in a latency number.
    ///
    /// **The repair is decomposition, not persuasion.** A question needing more stages than this
    /// is more than one question: ask them as separate compositions and combine the answers, which
    /// is also what makes each one's trace readable. The ceiling is far above anything a
    /// hand-authored plan reaches; a plan meeting it is usually generated in a loop.
    ///
    /// Raised in the SHAPE pass, so it costs nothing to receive — refused before any embedding or
    /// database contact, on every door. That placement is only legal because the number is
    /// published: a client refuses what the CONTRACT forbids, never what one deployment chose, and
    /// widening it is a wire-contract change visible in `openapi.json`.
    TooManyStages,
    /// A stage's `intention.query` is longer than the contract admits.
    ///
    /// `[added — 2026-08-28]` The second member of the declaration family
    /// [`RefusalReason::TooManyStages`] opened, and it is raised for the same reason in the same
    /// place: the ceiling is
    /// [`Intention::query`](super::composition::Intention::query)' published `max_length`, so a
    /// client refuses what the CONTRACT forbids rather than what one deployment chose.
    ///
    /// **What it closes is work paid for and then discarded.** The embedder tokenizes the whole
    /// string and truncates the ENCODING to 512 tokens (`temper-ingest`'s `embed_batch` →
    /// `truncate_encoding`), so every byte past the model's window is tokenized, paid for, and
    /// thrown away. The cap sits far above 512 tokens of English, so no question anyone asks meets
    /// it.
    ///
    /// **Refused rather than truncated**, which is this contract's standing choice: a silently
    /// shortened question is a different question answered confidently, the substitution
    /// [`RefusalReason::FilterNotApplicable`]'s sites exist to prevent one field over.
    ///
    /// Counted in **bytes**, not characters. The bound exists to bound work and transfer, both of
    /// which are byte-shaped, and a char count would admit four times the bytes for a plan written
    /// in a non-Latin script.
    IntentionTooLong,
    /// An [`IdSet`](super::id_set::IdSet) carries more ids than the contract admits.
    ///
    /// `[added — 2026-08-28]` Third member of the same family, published as `max_items` on
    /// [`IdSet::ids`](super::id_set::IdSet::ids) and raised in the shape pass for the same reason.
    ///
    /// **What it bounds is a product, not a list.** A caller's id set is compared against the
    /// visible corpus to produce the `unusable` tally every stage discloses, so its cost is
    /// `|caller ids| × |visible ids|` — the same `|candidates| × |second factor|` shape
    /// `MAX_PER_CANDIDATE_PROBES` was measured against, with the caller choosing the second factor
    /// again.
    ///
    /// **Distinct from [`RefusalReason::AnchorTakesOneId`], which is not retired by it.** That one
    /// refuses a *cogmap or context* bound carrying more than one id, because today's fragments
    /// take an `(anchor_table, anchor_id)` pair — a limitation of what this server has built, which
    /// an `anchor_ids uuid[]` would retire, and which therefore lives in the capability pass. This
    /// one is a contract fact about every kind and cannot move without a wire change.
    TooManyIds,
    /// The composition asks the server to embed more question text than it can inside its budget.
    ///
    /// `[added — 2026-08-28]` The one member of the declaration family that is **not** a contract
    /// fact, and it is raised in the CAPABILITY pass for exactly that reason: what a deployment can
    /// embed inside `DEFAULT_QUERY_EMBED_BUDGET_MS` is a property of the machine it runs on, not of
    /// the wire. A beefier deployment could raise it, and a client refusing on this number against
    /// a server that raised it would refuse a plan that server answers — which is what the shape
    /// pass may never do. Its unpublished siblings `MAX_PER_CANDIDATE_PREDICATES` and
    /// `MAX_PER_CANDIDATE_PROBES` are the same shape: cost bounds over a SUM, unexpressible per
    /// field, and capability for the same reason.
    ///
    /// **It counts only what the SERVER must embed** — stages whose `intention` carries no vector.
    /// A caller who precomputed has already paid that cost, and refusing them for it would bound
    /// work nobody does.
    ///
    /// **The repair is fewer or shorter questions, and it is a real repair**: over the budget no
    /// stage gets a vector at all, so the alternative to this refusal is not a slower answer, it is
    /// every find stage refusing `embedding_unavailable` at once with nothing saying why.
    IntentionBudgetExceeded,
    /// A narrowing list carries more values than the contract admits.
    ///
    /// `[added — 2026-08-28, found in review]` `ResourceFilter::doc_type`, `ResourceFilter::tags`
    /// and `EdgeFilter::labels` are the three narrowings that cost nothing per candidate — array
    /// containment and `= ANY` are single operations whatever their length — which is precisely why
    /// nothing had capped them. What they cost is BODY: ten thousand one-character labels per stage
    /// serialized to 4.7 MB and validated `Ok`, so the door answered a plan its own contract admits
    /// with a bare 413. See `MAX_FILTER_VALUES`.
    ///
    /// Also an artifact predicate path past `MAX_ARTIFACT_PATH_DEPTH` segments, or an artifact ask's
    /// `intent` or `shape_states` longer than its vocabulary (with `teaches.terms`). And a composition
    /// whose artifact filters together carry more asks than `MAX_ASKS_PER_REQUEST` or name more
    /// distinct shapes than `MAX_ASKED_SHAPES` — refused before any shape is loaded.
    TooManyFilterValues,
    /// A list that means a SET names the same member twice.
    ///
    /// `[added — 2026-08-28, found in review]` `ReturnSpec::with` and `EdgeFilter::edge_kinds` are
    /// both closed vocabularies carried as lists, and a repeat in either changes nothing about the
    /// answer — hydrating a section twice hydrates it once, and walking `leads_to` twice walks it
    /// once. Left admitted, the repeat is a caller's only way to make an unbounded body out of a
    /// bounded vocabulary: `with: [open_meta; 10_000]` per return validated `Ok` at **9.6 MB**
    /// `[measured — 2026-08-28]`.
    ///
    /// **Refusing rather than deduplicating**, which is this contract's standing choice and the
    /// same one [`RefusalReason::DuplicateReturnStage`] made one field over: silently collapsing a
    /// caller's list answers a question they did not quite ask, and says nothing about it.
    /// De-duplicating is also what makes the bound disappear — the count would be silently
    /// clamped to the vocabulary size, which is a cost decision taken by omission.
    DuplicateSetMember,
    /// A caller-supplied query vector is not the shape this server's vector space has.
    ///
    /// `[added — 2026-08-28, found in review]` `Intention::embedding` carried no bound at all,
    /// which made it the largest unbounded field on the contract — a million floats on one stage is
    /// 4 MB that validates cleanly, times [`super::composition::MAX_STAGES`] stages.
    ///
    /// **Not a `TooMany…`**, and the difference is what a caller can act on. A wrong-length vector
    /// is not a large question; it is a vector for a different space, and 767 floats is exactly as
    /// wrong as 769. Before this it reached pgvector, whose dimension complaint the door redacts to
    /// an opaque 500 — a caller told nothing at all, by the surface whose contract is that every
    /// refusal arrives at once and in their own vocabulary.
    MalformedEmbedding,
    /// The composition returns no stages, so it answers nothing.
    NoReturns,
    /// Two stages share a name.
    DuplicateStageName,
    /// A set combination needs two or more inputs.
    CombinatorArity,
    /// A stage references a stage that was never declared.
    DanglingReference,
    /// A stage is named more than once in `returns`.
    DuplicateReturnStage,
    /// A stage carries two inputs in the same relation — two seeds, or two bounds.
    ///
    /// `[added — 2026-08-14]` with the widening of `ActInvocation::inputs` from one slot to a list.
    /// The list exists so a stage can hold a seed **and** a bound at once; it is deliberately not a
    /// general fan-in `[decided — 2026-08-14, Pete]`.
    ///
    /// **Refused rather than unioned, and that is the whole point of the variant.** Merging two
    /// seed sets is `CombineOp::Union` — an existing stage the caller declares, that appears in the
    /// trace, and whose `produced` count a reader can see. Doing it implicitly inside one act's
    /// input list would be the same merge with no stage, no tally and no disclosure, which is the
    /// silent-substitution class this contract keeps closing.
    ///
    /// It lives in the SHAPE pass: a duplicate relation is malformed whatever the act, so no
    /// declaration is consulted to decide it.
    DuplicateInputRelation,
    /// A returned stage's rows have no single ordering quantity to score them.
    ///
    /// `[renamed from CombinatorNotReturnable — 2026-08-14]` The old name pinned one CAUSE — a
    /// combinator, whose rows come from two or more acts — when the rule is about the consequence,
    /// and a second cause arrived: `find-resources-with` selects a set and orders nothing, so a
    /// stage running it has no quantity either. Two reasons for one consequence would make a
    /// client's handling depend on which route produced it, when the repair is the same: return
    /// something that ranks, and use this stage as its input.
    StageNotReturnable,
    /// A stage whose output is a PAGE is named as another stage's input — a bound, a seed, or a
    /// combinator operand. Today that is a `list-resources-with` stage.
    ///
    /// The mirror of [`RefusalReason::StageNotReturnable`]. A page looks exactly like the set it
    /// is a sample of, so piping it on would bound a later stage to an arbitrary subset while
    /// looking like a narrowing — and as a `difference` subtrahend it reports every match past the
    /// page as absent, under `extent: complete`. The repair is to select with
    /// `find-resources-with`, pipe that, and return `list-resources-with`.
    StageNotPipeable,
    /// `returns` names a stage that was never declared.
    UnknownReturnStage,
    /// The composition contains a cycle; a query DAG must be acyclic.
    Cycle,
    /// The `act` name is not one this server declares. `ActName` is open, so this is reachable.
    UnknownAct,
    /// A property predicate was supplied with no key.
    EmptyPropertyKey,
    /// A `contains` predicate was supplied with no values, so it narrows nothing.
    EmptyContains,
    /// A property predicate names a field its subject carries as a column, never as a property
    /// row. In `resource_filter.properties`: `created` or `updated`, or their frontmatter names
    /// `temper-created` and `temper-updated`. In `edge_filter.properties`: `created`, `edge_kind`,
    /// `label`, `polarity` or `weight`.
    ///
    /// A property predicate reads only `kb_properties` rows, so it could match nothing, and the
    /// empty answer it would give looks exactly like an honest "none". The detail names the field,
    /// the container, and where the field is reached instead: the range `resource_filter.created`
    /// or `resource_filter.updated`, `edge_filter.edge_kinds` or `edge_filter.labels`, or that no
    /// filter narrows by it. The lists are `filter::RESOURCE_COLUMN_FIELDS` and
    /// `filter::EDGE_COLUMN_FIELDS`.
    ColumnNotAProperty,
    /// A `resource_filter` carries a field it does not declare, such as `created_at` for
    /// `created`. An unknown field would narrow nothing, so the stage would answer a wider question
    /// than the one asked and say nothing of it. The detail names the field (cut to 64 bytes) and
    /// lists the fields `resource_filter` declares. Raised by the server, which knows its own field
    /// set, so a plan sent to a newer server that declares the field is not refused.
    UnknownFilterField,
    /// A `resource_filter.created` or `resource_filter.updated` range has both ends and its `from`
    /// is not before its `until`. `from` is inclusive and `until` exclusive, so no timestamp lies
    /// in it, and its empty answer would look exactly like an honest "none". The detail names the
    /// range.
    InvertedRange,
    /// A `resource_filter.created` or `resource_filter.updated` range end is earlier than
    /// `-4713-11-24T00:00:00Z` (4714-11-24 BC), the earliest instant a resource timestamp can be
    /// stored at. No resource can lie there, and the store cannot compare against it. The detail
    /// names the range and the end.
    TimestampOutOfRange,
    /// A property-predicate value — a `contains` value, a `compare` bound or a facet value — is
    /// larger than 16384 bytes, or carries more than 256 nested array elements or object members.
    ///
    /// The probe cap counts values, not bytes, so without this one value of any size validated.
    /// The refusal names the predicate's position and the limit, never the value: echoing a value
    /// refused for its size would return the oversized payload in the error body.
    PropertyValueTooLarge,
    /// The property-predicate values across the whole composition sum past 524288 bytes.
    ///
    /// Composition-level, like `too_many_stages`. It is what keeps the largest
    /// legal composition inside the query door's body limit once each value may be 16 KiB.
    PropertyValueBudgetExceeded,
    /// A narrowing string — a label, tag, `doc_type`, facet or property key, `stage`, `status`,
    /// `owner` or `title_contains` — is longer than its published cap: 256 bytes, or 4096 for
    /// `title_contains`, counted as JSON-escaped bytes.
    ///
    /// The count caps bound how many strings a stage carries, never how long each is; without
    /// this a plan inside every count cap could exceed the body limit and meet a bare 413. The
    /// refusal names the field and the limit, never the string.
    FilterStringTooLong,
    /// A list whose entries must be distinct carries more than any legal plan can: `returns` or a
    /// combine stage's `inputs` past 64, or an act's `inputs` past 2 (one per relation).
    ///
    /// Refused once, up front, like `too_many_stages`, so no check runs once per entry: an
    /// over-long list would otherwise answer with a refusal list many times its own size.
    ListTooLong,
    /// The composition's caller text — narrowing strings, facet and predicate values, questions —
    /// exceeds 786432 bytes counted as the most expansive encoder that escapes per character would
    /// send it.
    ///
    /// What makes a legal plan fit the body limit under any encoder that escapes per character.
    TextBudgetExceeded,

    // ── Asking data artifacts by what they are `[added — 2026-10-19]` ─────────────────────────
    //
    // Spec `2026-10-19-asking-artifacts-by-what-they-are` §3.5. Every one is decided before
    // execution, against a shape loaded before the gate (§4.3), so none of them is runtime. The
    // first three are refusal steps 1–3 and come from the load; the rest are step 4 and carry
    // `PlanRefusal::teaches`. `artifact_ask::AskSession::validate` raises all of them but
    // `ask_scope_conflict`, which the composition validator raises over the asks a stage admitted.
    /// The ask names a shape that does not exist or that the asker cannot read. One reason and one
    /// fixed detail for both, so a refusal is never an existence oracle.
    ShapeNotAskable,
    /// The ask names a folded shape version. It is never re-pointed at the successor: the
    /// predicates were written against a schema that no longer governs. `teaches` carries the
    /// version now in force, when there is one.
    ShapeSuperseded,
    /// The shape's schema does not compile under the no-fetch compiler, or is larger than the
    /// walk reads and so is never compiled (then `teaches.beyond_bound` is `schema_bytes`). The
    /// detail is a fixed sentence, naming for an uncompilable schema the first keyword or cap the
    /// compile refused and its schema path — schema text the asker can already read; the
    /// compiler's text is never echoed.
    ShapeSchemaUncompilable,
    /// An artifact predicate's path has no segments, so it would address the whole document.
    EmptyArtifactPath,
    /// An artifact predicate's path is not one the shape declares, or lies beyond a bound of the
    /// schema walk. `teaches` carries the askable paths, and the bound when one was met.
    PathOutsideShape,
    /// The operator is not feasible at the path — `compare` where the path declares no orderable
    /// type, or with a bound of a type not declared there. `teaches` carries the path's facts and
    /// feasible operators.
    OperatorOutsideShape,
    /// A value lies outside what the shape declares at its path: not of a declared type, not an
    /// enum member, or not an admissible array element. `teaches` carries the declared values and
    /// says that stored content is not closed by its shape, with the route to the rest.
    ValueOutsideShape,
    /// An ask's `intent` names a term outside `current` / `member` / `pinned`. `teaches` names the
    /// set.
    UnknownArtifactIntent,
    /// An ask's `shape_states` names a term outside the three a live shape admits — including
    /// `never_declared`, which no artifact under a live shape can have. `teaches` names the set.
    UnknownShapeState,
    /// An ask's scope cannot be one home: a stage anchored to a home that is not the shape's, or
    /// two asks in one filter whose shapes live in different homes. Either is empty by
    /// construction, since a resource has exactly one home. `teaches` names the shapes' homes.
    AskScopeConflict,
    /// An artifact predicate value carries U+0000, in a string or an object key. No stored content
    /// can hold it — jsonb cannot represent the character — so the value could match nothing, and
    /// binding it would be a database error where a refusal belongs.
    UnstorableValue,
    /// A batch read's `limit` is 0, or above the page ceiling `MAX_ARTIFACT_PAGE_ROWS` (200).
    /// Refused, never clamped, with no stage, and beside the ask's own refusals: a caller asking
    /// for more than a page holds is told so rather than handed a short page it might read as the
    /// end. The detail names the body field.
    PageLimitOutOfRange,
    /// A `find-about-within` stage carries no bound — no input in the `bound` relation.
    ///
    /// The act is "a concept, plus a set to search inside", and without the set it would draw from
    /// everything the caller can see, answering a wider question than the plan names. Refused
    /// rather than run and disclosed: `find-about-anywhere` is the exact unbounded equivalent, so
    /// the repair is one of two — rename the act to `find-about-anywhere`, or add a bound (a
    /// caller id set, or an upstream stage) to search inside.
    MissingBound,

    /// A reason outside the declared vocabulary.
    ///
    /// `[corrected — 2026-08-09]` This said "Never constructed by this crate — only by
    /// deserializing a producer newer than this consumer." **That was false at the time**:
    /// `validate` constructed it for twelve topology and vocabulary refusals, kebab-case, while
    /// every declared variant was snake_case — a client's vocabulary was two conventions at once.
    /// Found in review; recorded rather than repaired then, because promoting twelve strings to
    /// variants is a wire change and nothing consumed them yet — `/api/query` did not exist, so
    /// the change was free and the door was the moment it would stop being free.
    ///
    /// `[promoted — 2026-08-12]` That moment arrived first: the twelve are now the variants
    /// above, and this crate no longer constructs `Other` for anything. What `Other` is FOR now is
    /// exactly what its original doc said — a reason from a producer newer than this consumer, one
    /// this binary has never been taught to name. Deserializing it never fails; `is_known` answers
    /// `false`; a caller degrades gracefully instead of losing the whole response to a parse error.
    #[serde(untagged)]
    Other(String),
}

impl RefusalReason {
    /// Whether this is a reason the running binary knows how to interpret.
    pub fn is_known(&self) -> bool {
        !matches!(self, RefusalReason::Other(_))
    }
}

/// A refusal, distinct from a failure and from an honest empty.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "web-api", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "typescript", ts(export, export_to = "query.ts"))]
#[cfg_attr(feature = "mcp", derive(schemars::JsonSchema))]
pub struct ActRefusal {
    pub reason: RefusalReason,
    /// Human-readable, disclosed at the depth the asker's standing allows.
    pub detail: String,
}

// `RefusalDisposition {halt | degrade_and_disclose}` used to live here, as
// `Composition.on_stage_refusal`. Both are gone — see the block where the field was, in
// `composition.rs`. The short version: it described a case that cannot occur, and the one runtime
// refusal that CAN occur is composition-wide rather than per-stage and has two observationally
// near-identical settings. The type comes back with the field if a later runtime refusal genuinely
// wants a choice; re-adding an optional field is additive, shipping a required one against a case
// with no referent is not. `[decided — 2026-08-08, Pete]`

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn there_are_exactly_four_dispositions() {
        let all = [
            StageDisposition::Answered,
            StageDisposition::Empty,
            StageDisposition::Withheld,
            StageDisposition::Refused,
        ];
        let rendered: Vec<String> = all
            .iter()
            .map(|d| serde_json::to_string(d).unwrap())
            .collect();
        assert_eq!(
            rendered,
            ["\"answered\"", "\"empty\"", "\"withheld\"", "\"refused\""]
        );
    }

    #[test]
    fn disposition_is_closed_unknown_values_fail_to_parse() {
        // Closedness is the property that lets consumers match exhaustively. Adding a fifth
        // variant is a BREAKING change (design §6.1) precisely because of this test.
        assert!(serde_json::from_str::<StageDisposition>("\"partially_answered\"").is_err());
    }

    #[test]
    fn empty_and_refused_are_distinguishable() {
        // An honest zero and a declined question are different answers; collapsing them is the
        // refusal-dialect divergence this contract exists to end.
        assert_ne!(
            serde_json::to_string(&StageDisposition::Empty).unwrap(),
            serde_json::to_string(&StageDisposition::Refused).unwrap()
        );
    }

    #[test]
    fn refusal_carries_a_reason_and_round_trips() {
        let r = ActRefusal {
            reason: RefusalReason::UnsupportedBoundKind,
            detail: "act `find-exact` does not accept bounds of kind `region`".to_string(),
        };
        assert_eq!(
            serde_json::from_str::<ActRefusal>(&serde_json::to_string(&r).unwrap()).unwrap(),
            r
        );
    }

    #[test]
    fn refusal_reason_is_open_so_a_new_way_to_decline_is_additive() {
        // Design §6.1 ruled on `act` (open) and `disposition` (closed) and never on refusals; v0
        // shipped this closed by default. A closed enum would make every future reason a breaking
        // change, so it is open and a known variant reports `is_known`.
        let r: RefusalReason =
            serde_json::from_str("\"quota_exhausted\"").expect("unknown reason must parse");
        assert_eq!(r, RefusalReason::Other("quota_exhausted".to_string()));
        assert!(!r.is_known());
        assert!(RefusalReason::UnsupportedBoundKind.is_known());
    }

    #[test]
    fn the_removed_expression_reason_is_no_longer_a_known_variant() {
        // There is no expression language (spec §9.1), so nothing can raise this. `RefusalReason`
        // is OPEN, so removing it now costs nothing and re-adding it later is additive. Keeping a
        // reason nothing can raise is a claim about the system with no referent.
        let r: RefusalReason = serde_json::from_str("\"expression_not_pushdownable\"").unwrap();
        assert_eq!(
            r,
            RefusalReason::Other("expression_not_pushdownable".to_string())
        );
        assert!(
            !r.is_known(),
            "an old producer's value degrades to Other, it does not fail"
        );
    }

    #[test]
    fn the_disposition_enum_stays_closed_while_refusals_open() {
        // The two openness rules are deliberately different and must not converge: a consumer
        // matches four dispositions exhaustively, but must tolerate a reason it has never seen.
        assert!(serde_json::from_str::<StageDisposition>("\"quota_exhausted\"").is_err());
        assert!(serde_json::from_str::<RefusalReason>("\"quota_exhausted\"").is_ok());
    }

    #[test]
    fn the_removed_refusal_disposition_degrades_rather_than_failing_for_an_old_producer() {
        // `RefusalDisposition` is gone with its field. Anything that used to send `"halt"` now
        // sends an ignored unknown field, and nothing here can raise the old values — this pins
        // that the removal did not leave a parse hazard behind, the same way the retired
        // `expression_not_pushdownable` reason is pinned above.
        assert!(serde_json::from_str::<RefusalReason>("\"halt\"").is_ok());
        assert!(!serde_json::from_str::<RefusalReason>("\"halt\"")
            .unwrap()
            .is_known());
    }

    #[test]
    fn exactly_one_refusal_reason_is_runtime_and_the_rest_are_static() {
        // The property the 400-carries-everything design rests on: if a second reason ever becomes
        // runtime-only, `POST /api/query` can no longer promise that a composition which passes
        // validation will not refuse mid-flight for a reason it could have named up front.
        //
        // Not derivable from the type — openness means the enum cannot enumerate itself — so this
        // is a declared list, and the assertion is that the declared runtime set has exactly one
        // member. A reader adding a runtime reason has to come here and say so.
        const RUNTIME: [RefusalReason; 1] = [RefusalReason::EmbeddingUnavailable];
        assert_eq!(RUNTIME.len(), 1);
        assert!(RUNTIME[0].is_known());
        assert_eq!(
            serde_json::to_string(&RefusalReason::EmbeddingUnavailable).unwrap(),
            "\"embedding_unavailable\""
        );
    }

    #[test]
    fn every_refusal_this_crate_raises_is_a_known_reason() {
        // `is_known` answered `false` for twelve reasons the server itself emitted, and those twelve
        // were kebab-case while every declared variant was snake_case — so a client's vocabulary was
        // two conventions. Recorded in review and deferred to the door, which is now.
        for reason in [
            RefusalReason::NoStages,
            RefusalReason::TooManyStages,
            RefusalReason::IntentionTooLong,
            RefusalReason::TooManyIds,
            RefusalReason::IntentionBudgetExceeded,
            RefusalReason::TooManyFilterValues,
            RefusalReason::DuplicateSetMember,
            RefusalReason::MalformedEmbedding,
            RefusalReason::NoReturns,
            RefusalReason::MissingBound,
            RefusalReason::DuplicateStageName,
            RefusalReason::CombinatorArity,
            RefusalReason::DanglingReference,
            RefusalReason::DuplicateReturnStage,
            RefusalReason::StageNotReturnable,
            RefusalReason::UnknownReturnStage,
            RefusalReason::Cycle,
            RefusalReason::UnknownAct,
            RefusalReason::EmptyPropertyKey,
            RefusalReason::EmptyContains,
            RefusalReason::ColumnNotAProperty,
            RefusalReason::UnknownFilterField,
            RefusalReason::InvertedRange,
            RefusalReason::TimestampOutOfRange,
            RefusalReason::PropertyValueTooLarge,
            RefusalReason::PropertyValueBudgetExceeded,
            RefusalReason::FilterStringTooLong,
            RefusalReason::ListTooLong,
            RefusalReason::TextBudgetExceeded,
            RefusalReason::ShapeNotAskable,
            RefusalReason::ShapeSuperseded,
            RefusalReason::ShapeSchemaUncompilable,
            RefusalReason::EmptyArtifactPath,
            RefusalReason::PathOutsideShape,
            RefusalReason::OperatorOutsideShape,
            RefusalReason::ValueOutsideShape,
            RefusalReason::UnknownArtifactIntent,
            RefusalReason::UnknownShapeState,
            RefusalReason::AskScopeConflict,
            RefusalReason::UnstorableValue,
            RefusalReason::PageLimitOutOfRange,
        ] {
            assert!(
                reason.is_known(),
                "{reason:?} must not deserialize as `Other`"
            );
        }
    }

    #[test]
    fn the_artifact_ask_reasons_have_the_wire_names_the_spec_gives_them() {
        // Spec 2026-10-19-asking-artifacts-by-what-they-are §3.5 names each; the wire is what a
        // client matches on, so the spelling is pinned rather than left to `rename_all`.
        for (reason, wire) in [
            (RefusalReason::ShapeNotAskable, "shape_not_askable"),
            (RefusalReason::ShapeSuperseded, "shape_superseded"),
            (
                RefusalReason::ShapeSchemaUncompilable,
                "shape_schema_uncompilable",
            ),
            (RefusalReason::EmptyArtifactPath, "empty_artifact_path"),
            (RefusalReason::PathOutsideShape, "path_outside_shape"),
            (
                RefusalReason::OperatorOutsideShape,
                "operator_outside_shape",
            ),
            (RefusalReason::ValueOutsideShape, "value_outside_shape"),
            (
                RefusalReason::UnknownArtifactIntent,
                "unknown_artifact_intent",
            ),
            (RefusalReason::UnknownShapeState, "unknown_shape_state"),
            (RefusalReason::AskScopeConflict, "ask_scope_conflict"),
            (RefusalReason::UnstorableValue, "unstorable_value"),
        ] {
            let json = serde_json::to_string(&reason).unwrap();
            assert_eq!(json, format!("\"{wire}\""));
            assert_eq!(
                serde_json::from_str::<RefusalReason>(&json).unwrap(),
                reason
            );
        }
    }

    #[test]
    fn a_promoted_reason_round_trips_in_snake_case() {
        let json = serde_json::to_string(&RefusalReason::DanglingReference).unwrap();
        assert_eq!(json, "\"dangling_reference\"");
        assert_eq!(
            serde_json::from_str::<RefusalReason>(&json).unwrap(),
            RefusalReason::DanglingReference
        );
    }

    #[test]
    fn other_still_carries_a_reason_from_a_newer_producer() {
        // `Other` is not vestigial after the promotion — this is its actual purpose.
        let reason: RefusalReason = serde_json::from_str("\"some_future_reason\"").unwrap();
        assert!(!reason.is_known());
    }

    #[test]
    fn a_missing_question_and_a_failed_embedding_are_different_refusals() {
        // The contradiction this pair was written to close. One is static and about the caller's
        // request (no words to search for); the other is runtime and about the server's own
        // failure to embed on their behalf. Collapsing them would either refuse every API caller
        // who cannot precompute a vector, or report a server-side failure as a caller mistake.
        assert_ne!(
            RefusalReason::MissingIntention,
            RefusalReason::EmbeddingUnavailable
        );
        assert_eq!(
            serde_json::to_string(&RefusalReason::MissingIntention).unwrap(),
            "\"missing_intention\""
        );
    }

    #[test]
    fn a_missing_bound_has_its_own_wire_name() {
        // A client matching on the wire repairs an unbounded `find-about-within` differently from a
        // missing question, so the spelling is pinned rather than left to `rename_all`.
        let json = serde_json::to_string(&RefusalReason::MissingBound).unwrap();
        assert_eq!(json, "\"missing_bound\"");
        assert_eq!(
            serde_json::from_str::<RefusalReason>(&json).unwrap(),
            RefusalReason::MissingBound
        );
    }
}

#[cfg(test)]
mod deleted_reason_skew {
    use super::RefusalReason;

    /// **A deleted reason does NOT break a newer client's parse**, and this asserts it rather than
    /// reasoning about it `[2026-08-15]`. `RefusalReason` carries `#[serde(untagged)] Other(String)`,
    /// so `unknown_filter_value` — removed in this change — deserializes into `Other` on a client
    /// built after the removal and talking to a server built before it. `is_known` answers `false`
    /// and the caller degrades instead of losing the whole response.
    ///
    /// Written because the deletion note above first claimed the OPPOSITE — that a Rust client
    /// would fail the parse — which was a confident, wrong statement of exactly the kind that gets
    /// cited later to justify a removal that genuinely would break one. Found in review.
    #[test]
    fn a_reason_this_binary_no_longer_names_degrades_rather_than_failing_the_parse() {
        let r: RefusalReason = serde_json::from_str("\"unknown_filter_value\"")
            .expect("the escape hatch must absorb it");
        assert_eq!(r, RefusalReason::Other("unknown_filter_value".to_string()));
        assert!(!r.is_known());
        // And it round-trips as the BARE STRING it arrived as, not as a re-tagged object — which is
        // what makes the degradation invisible to a downstream consumer rather than corrupting.
        assert_eq!(
            serde_json::to_string(&r).unwrap(),
            "\"unknown_filter_value\""
        );
    }
}
