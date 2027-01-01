//! Data artifact tools — visibility-gated reads and auth-gated writes over
//! `kb_data_artifacts`.
//!
//! Execution crosses the DEPLOYED API over the wire (beat G4 — the last direct
//! cluster): `list` → `GET /api/resources/{id}/artifacts`, `get` →
//! `GET /api/data-artifacts/{artifact_id}` (the flat read, route-first in PR #968 —
//! the tool carries no `resource_id` and the nested route could not be its door),
//! `commit` → `POST /api/resources/{id}/artifacts`, `ask` →
//! `POST /api/data-artifacts/ask` (the batch read, relayed unread). Each call forwards the
//! caller's bearer via the per-request temper-client relay built from the request's `Parts`.
//!
//! The per-act envelope (`confidence` / `persona` / `reasoning` / `rationale` /
//! `model` / `invocation_id` / `correlation_id`) maps STRAIGHT into the wire
//! request's `act` — never defaulted, never dropped (the G3c act-ride discipline).
//!
//! # Declared parity deltas (the direct faces pinned by
//! # `ingest_blobs_artifacts_parity_test.rs`, flipped here deliberately)
//!
//! - **`get` on an absent or invisible artifact**: the direct read answered
//!   200-text ("Artifact not found or not visible to you.") — a success-shaped
//!   absence. The flat route 404s (the leak-safe posture, folded rows included): the
//!   door renders `invalid_params` with the server's own sentence ("artifact not
//!   found").
//!
//! Every other arm maps arm-for-arm: commit's write-access refusal keeps the tool's
//! own sentence under `invalid_params`; the typed `DataArtifactRefusal` 400 travels
//! under its own code and renders `invalid_params` with the refusal's own words
//! (mapped from the DEDICATED client variant, never the generic 400 catch-all);
//! `NotFound` answers the server's sentence bare (the direct map's bare sentences,
//! no prefix to drop — the direct map never prefixed this family's NotFound/BadRequest
//! arms).

use rmcp::model::CallToolResult;
use schemars::JsonSchema;
use serde::Deserialize;
use uuid::Uuid;

use temper_client::error::ClientError;
use temper_core::types::artifact_ask::{AskRequest, AskResponse};
use temper_core::types::authorship::ActInput;
use temper_core::types::data_artifact::{
    ArtifactCommitRequest, ArtifactCursor, ArtifactListParams, ArtifactPageRefusal,
    ArtifactPageRequest, KindOwnerInput, MAX_ARTIFACT_PAGE_ROWS,
};
use temper_core::types::ids::{DataArtifactId, ResourceId};
use temper_core::types::resource::SortOrder;

use super::refusals::{map_refusable_error, Refused};
use crate::service::{api_error_cause, AcrossAuth, TemperMcpService};
use crate::tools::resources::with_note;

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ListArtifactsInput {
    /// The resource ID (UUID or decorated `slug-<uuid>` form).
    pub resource_id: String,
    /// Filter by the bare family name (e.g. `"measurement"`).
    #[serde(default)]
    pub kind: Option<String>,
    /// Filter by selection intent: `"current"`, `"member"`, or `"pinned"`.
    #[serde(default)]
    pub intent: Option<String>,
    /// Include folded (superseded) artifacts. Default: false.
    #[serde(default)]
    pub include_folded: Option<bool>,
    /// Answer one bounded page of at most this many artifacts (1 to 200), as
    /// `{"artifacts": [...], "next": {...} | null}`. Omit it to receive
    /// every artifact as a bare array, the unbounded default, which is retiring.
    #[serde(default)]
    #[schemars(range(min = 1, max = MAX_ARTIFACT_PAGE_ROWS))]
    pub limit: Option<u32>,
    /// Direction of a bounded page over `(created, artifact_id)`: `asc`, oldest first (the
    /// default), or `desc`, newest first. Only with `limit`; keep it the same on every page.
    #[serde(default)]
    pub order: Option<SortOrder>,
    /// Continue after this position: the previous page's `next`, passed back unchanged. Only
    /// with `limit`, and with the same filters and `order` as the page that answered it.
    #[serde(default)]
    pub after: Option<ArtifactCursor>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct GetArtifactInput {
    /// The artifact ID (UUID or decorated `slug-<uuid>` form).
    pub artifact_id: String,
}

// ── Tool handlers ──────────────────────────────────────────────────────────────

/// The filters and the bounded request a `list_data_artifacts` call asks for, or `None` for
/// every artifact.
///
/// `limit` is the demarcation, as on the route. The paging inputs are checked by
/// [`ArtifactListParams::page_request`], so the tool refuses exactly the combinations the route
/// refuses (`after` or `order` without `limit`, a `limit` of 0 or above 200), worded in this
/// tool's inputs by [`refusal_in_inputs`], before anything is relayed.
fn list_request(
    input: &ListArtifactsInput,
) -> Result<(ArtifactListParams, Option<ArtifactPageRequest>), rmcp::ErrorData> {
    let params = ArtifactListParams {
        kind: input.kind.clone(),
        intent: input.intent.clone(),
        include_folded: input.include_folded,
        counts: None,
        limit: input.limit,
        after_created: input.after.map(|cursor| cursor.created),
        after_id: input.after.map(|cursor| cursor.artifact_id.uuid()),
        order: input.order,
    };
    let request = params
        .page_request()
        .map_err(|refusal| rmcp::ErrorData::invalid_params(refusal_in_inputs(refusal), None))?;
    Ok((params, request))
}

/// A paging refusal, worded in this tool's inputs (`limit`, `order`, `after`) rather than the
/// route's query parameters (`after_created`, `after_id`).
///
/// The combinations refused are the route's (`page_request` decides them); only the words are
/// this door's. The match is exhaustive on purpose: a new refusal fails to compile here until
/// it is worded for MCP.
fn refusal_in_inputs(refusal: ArtifactPageRefusal) -> String {
    match refusal {
        ArtifactPageRefusal::LimitZero => {
            "`limit` must be at least 1; a page of zero artifacts cannot make progress".to_string()
        }
        ArtifactPageRefusal::LimitAboveCeiling { limit } => format!(
            "`limit` {limit} is above the ceiling of {MAX_ARTIFACT_PAGE_ROWS} artifacts per page; \
             ask for at most {MAX_ARTIFACT_PAGE_ROWS} and continue by passing `next` as `after`"
        ),
        // `after` is one object carrying both halves, so this tool cannot send half of one;
        // worded anyway, because the match must cover every refusal.
        ArtifactPageRefusal::AfterIncomplete => {
            "`after` names one position and must carry both `created` and `artifact_id`".to_string()
        }
        ArtifactPageRefusal::AfterWithoutLimit => {
            "`after` continues a bounded list and requires `limit`; without `limit` every \
             artifact is returned and there is nothing to continue"
                .to_string()
        }
        ArtifactPageRefusal::OrderWithoutLimit => {
            "`order` directs a bounded list and requires `limit`; without `limit` every artifact \
             is returned oldest first"
                .to_string()
        }
    }
}

pub async fn list_artifacts(
    svc: &TemperMcpService,
    parts: &http::request::Parts,
    input: ListArtifactsInput,
) -> Result<CallToolResult, rmcp::ErrorData> {
    let resource_id = parse_resource_ref(&input.resource_id)?.uuid();
    let (params, request) = list_request(&input)?;
    let client = svc.relay_client(parts)?;

    // With `limit`, one page, and the envelope carries where to continue (`next`, `null` on the
    // last page): a tool result has no header to put it in. Without `limit`, the unchanged
    // answer: drain the bounded list a page at a time and answer the bare array of every
    // artifact.
    match request {
        Some(request) => {
            let page = client
                .data_artifacts()
                .list_page(resource_id, &params, request)
                .await
                .across_auth(|e| map_err(e, "list_data_artifacts"))?;
            compact_result("list_data_artifacts", &page)
        }
        None => {
            let every = client
                .data_artifacts()
                .list_all(resource_id, &params)
                .await
                .across_auth(|e| map_err(e, "list_data_artifacts"))?;
            compact_result("list_data_artifacts", &every)
        }
    }
}

pub async fn get_artifact(
    svc: &TemperMcpService,
    parts: &http::request::Parts,
    input: GetArtifactInput,
) -> Result<CallToolResult, rmcp::ErrorData> {
    let artifact_id = parse_artifact_ref(&input.artifact_id)?;

    let artifact = svc
        .relay_client(parts)?
        .data_artifacts()
        .get_by_id(artifact_id.uuid())
        .await
        .across_auth(|e| match e {
            // The flat route 404s an absent or invisible artifact — the direct read's
            // 200-text posture flips to an error with the server's own sentence
            // (declared in the module header).
            ClientError::NotFound { message } => rmcp::ErrorData::invalid_params(message, None),
            ClientError::ResourceErased { id } => crate::tools::resources::erased_error(id),
            other => map_err(other, "get_data_artifact"),
        })?;

    compact_result("get_data_artifact", &artifact)
}

/// MCP input for `ask_data_artifacts`: one batch-read request, relayed unread.
///
/// **Declared as an `AskRequest` and relayed unread.** Its schema is `AskRequest`'s own
/// (`schemars(with)`), so the tool's input schema is the batch read's contract, not a restatement
/// of it, and an agent asks against exactly what `POST /api/data-artifacts/ask` reads. But this
/// door never deserializes it: whether a request is readable — its fields, its types, a whole
/// `after` — is the route's to decide, once, for both doors, and a request it cannot read comes back
/// as its own bounded `UNREADABLE_PLAN` sentence rather than as this door's deserializer quoting the
/// caller's input back.
///
/// **What "unread" still is, declared** (as for `run_query`'s `plan`): rmcp has already parsed the
/// tool arguments into JSON values and the relay re-serializes them, so the API reads this door's
/// encoding of the request, not the caller's bytes. A duplicate key keeps its last value here.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(transparent)]
#[schemars(with = "AskRequest")]
pub struct AskInput(pub serde_json::Value);

/// Ask one shape's artifacts what they hold: one page of the matching artifacts, whole.
///
/// Relays the request, unread, to `POST /api/data-artifacts/ask`. A refused ask returns
/// `invalid_params` carrying every refusal — the ask's and the request's — with the list as
/// structured `data`; an unreadable one returns `invalid_params` in the server's own words.
pub async fn ask_artifacts(
    svc: &TemperMcpService,
    parts: &http::request::Parts,
    input: AskInput,
) -> Result<CallToolResult, rmcp::ErrorData> {
    let client = svc.relay_client(parts)?;
    let page = client
        .data_artifacts()
        .ask(&input.0)
        .await
        .across_auth(|e| map_refusable_error("ask_data_artifacts", Refused::Ask, e))?;
    ask_result(&page)
}

/// The page as this tool answers it: **compact JSON, sent once**, as one text block and never also
/// as structured content. The page's byte budget (`ARTIFACT_ASK_PAGE_BYTES` in temper-services) is
/// sized for the relay on exactly those two conditions — escaping compact JSON into a string at
/// most doubles it, while pretty-printing adds indentation per nesting level that no byte budget
/// bounds, and a second copy would double it again.
pub fn ask_result(page: &AskResponse) -> Result<CallToolResult, rmcp::ErrorData> {
    compact_result("ask_data_artifacts", page)
}

/// An answer as every tool here that returns an artifact gives it (`list_data_artifacts`,
/// `get_data_artifact`, `ask_data_artifacts`, and `commit_data_artifact`, which echoes the artifact
/// it stored): **compact JSON**, as one text block. The relay escapes the block into its
/// response, which at most about doubles compact JSON, so an answer here stays within about twice
/// what the API serves for the same value. Pretty-printing would add a line break and indentation
/// for every array element and object member, which nothing bounds.
fn compact_result<T: serde::Serialize>(
    tool: &str,
    value: &T,
) -> Result<CallToolResult, rmcp::ErrorData> {
    let text = serde_json::to_string(value)
        .map_err(|e| rmcp::ErrorData::internal_error(format!("{tool}: {e}"), None))?;
    Ok(CallToolResult::success(vec![
        rmcp::model::ContentBlock::text(text),
    ]))
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct CommitArtifactInput {
    /// The resource ID (UUID or decorated `slug-<uuid>` form) that owns the artifact.
    pub resource_id: String,
    /// The bare family name, qualified by `kind_owner` (or defaulted from the resource's home).
    pub kind: String,
    /// Override the namespace half of the family name. Omit to let the server default it.
    #[serde(default)]
    pub kind_owner: Option<KindOwnerInput>,
    /// Selection intent: `"current"`, `"member"`, or `"pinned"`.
    pub intent: String,
    /// Ordering among peers. Meaningful for `member`; carried for all. Default: 0.0.
    #[serde(default)]
    pub precedence: f64,
    /// The structured payload as a JSON value. Hashed and stored verbatim.
    pub content: serde_json::Value,
    /// Artifacts this one replaces, by ID (UUID or decorated `slug-<uuid>` form). Empty = replaces nothing.
    #[serde(default)]
    pub supersedes: Vec<String>,
    /// Correlate this act with an open invocation envelope (its UUID).
    #[serde(default)]
    pub invocation_id: Option<String>,
    /// Stitch this write into an act-grain thread (a bare UUID you mint).
    #[serde(default)]
    pub correlation_id: Option<String>,
    /// Graded authorship confidence: `"tentative"`, `"probable"`, or `"confident"`.
    #[serde(default)]
    pub confidence: Option<String>,
    /// Free-text reasoning for the act (requires confidence).
    #[serde(default)]
    pub reasoning: Option<String>,
    /// Structured rationale for the act (requires confidence).
    #[serde(default)]
    pub rationale: Option<String>,
    /// Persona/role the author acted as (requires confidence).
    #[serde(default)]
    pub persona: Option<String>,
    /// Model that authored the act (requires confidence).
    #[serde(default)]
    pub model: Option<String>,
}

/// What to do about a commit nobody confirmed. It has no key to send again with.
const UNCONFIRMED_COMMIT_NOTE: &str =
    "The commit may have landed all the same: it got no clear answer. Wait a little, as the \
     server may still be finishing, then read the resource's artifacts of this kind with \
     list_data_artifacts, and commit again only if it is not there: a commit takes no idempotency \
     key, so a second one saves a second artifact.";

pub async fn commit_artifact(
    svc: &TemperMcpService,
    parts: &http::request::Parts,
    input: CommitArtifactInput,
) -> Result<CallToolResult, rmcp::ErrorData> {
    let resource_id = parse_resource_ref(&input.resource_id)?;

    let supersedes = input
        .supersedes
        .iter()
        .map(|s| parse_artifact_ref(s))
        .collect::<Result<Vec<_>, _>>()?;

    // The act envelope is built from the input's discrete authorship strings into
    // the wire's typed fields: the confidence band parses HERE (the tool's own
    // vocabulary refusal stays pre-wire), and the request carries the typed act —
    // never defaulted, never dropped (the G3c act-ride discipline).
    let confidence = match input.confidence.as_deref() {
        Some("tentative") => Some(temper_core::types::authorship::ConfidenceBand::Tentative),
        Some("probable") => Some(temper_core::types::authorship::ConfidenceBand::Probable),
        Some("confident") => Some(temper_core::types::authorship::ConfidenceBand::Confident),
        Some(other) => {
            return Err(rmcp::ErrorData::invalid_params(
                format!("unrecognized confidence '{other}'; expected tentative|probable|confident"),
                None,
            ))
        }
        None => None,
    };

    let request = ArtifactCommitRequest {
        kind: input.kind,
        kind_owner: input.kind_owner,
        intent: input.intent,
        precedence: input.precedence,
        content: input.content,
        supersedes,
        act: ActInput {
            invocation_id: input
                .invocation_id
                .as_deref()
                .map(|s| {
                    temper_core::refs::parse_ref(s)
                        .map(|id| temper_core::types::ids::InvocationId::from(id.0))
                })
                .transpose()
                .map_err(|e| rmcp::ErrorData::invalid_params(e.to_string(), None))?,
            correlation_id: input
                .correlation_id
                .as_deref()
                .map(|s| {
                    temper_core::refs::parse_ref(s)
                        .map(|id| temper_core::types::ids::CorrelationId::from(id.0))
                })
                .transpose()
                .map_err(|e| rmcp::ErrorData::invalid_params(e.to_string(), None))?,
            confidence,
            reasoning: input.reasoning,
            rationale: input.rationale,
            persona: input.persona,
            model: input.model,
        },
    };

    // A commit takes no key, so a second send after a lost answer could save a second artifact: this
    // client gives up the relay's one retry. It still re-sends after a busy answer, which applied
    // nothing.
    let client = svc.relay_client(parts)?.with_non_idempotent_attempts(1);
    let mut unconfirmed = None;
    let answer = match client
        .data_artifacts()
        .commit_reporting(resource_id.uuid(), &request)
        .await
    {
        Ok(response) => Ok(response),
        Err(failure) => {
            unconfirmed = failure
                .may_have_applied
                .then(|| UNCONFIRMED_COMMIT_NOTE.to_owned());
            Err(failure.error)
        }
    };
    let response = answer
        .across_auth(|e| match e {
            // The read-on-write commit against an unwritable resource keeps the tool's own
            // write-access sentence under invalid_params — the door's 403 renders bare
            // otherwise, and an agent repairing an auth gate reads the capability it lacks.
            ClientError::Forbidden | ClientError::ForbiddenDetail { .. } => {
                rmcp::ErrorData::invalid_params(
                    "Not authorized to commit artifacts to this resource: write access required."
                        .to_string(),
                    None,
                )
            }
            other => map_err(other, "commit_data_artifact"),
        })
        .map_err(|e| with_note(e, unconfirmed))?;

    compact_result("commit_data_artifact", &response)
}

fn parse_resource_ref(s: &str) -> Result<ResourceId, rmcp::ErrorData> {
    temper_core::refs::parse_ref(s)
        .map(|p| ResourceId::from(p.uuid()))
        .map_err(|e| rmcp::ErrorData::invalid_params(e.to_string(), None))
}

fn parse_artifact_ref(s: &str) -> Result<DataArtifactId, rmcp::ErrorData> {
    let s = s.trim();
    if let Ok(id) = Uuid::parse_str(s) {
        return Ok(DataArtifactId::from(id));
    }
    let parts: Vec<&str> = s.split('-').collect();
    if parts.len() >= 5 {
        let tail = parts[parts.len() - 5..].join("-");
        if let Ok(id) = Uuid::parse_str(&tail) {
            return Ok(DataArtifactId::from(id));
        }
    }
    Err(rmcp::ErrorData::invalid_params(
        format!("not an artifact ref (expected a UUID or `slug-<uuid>`): {s:?}"),
        None,
    ))
}

/// Wire refusals to rmcp. See the module header for the declared delta and the arm
/// table's sources.
fn map_err(e: ClientError, action: &str) -> rmcp::ErrorData {
    match e {
        ClientError::NotFound { message } => rmcp::ErrorData::invalid_params(message, None),
        ClientError::ResourceErased { id } => crate::tools::resources::erased_error(id),
        ClientError::Server {
            status: 400,
            message,
        }
        | ClientError::BadRequest { message } => {
            rmcp::ErrorData::invalid_params(api_error_cause(&message).to_string(), None)
        }
        ClientError::Conflict { message } => {
            rmcp::ErrorData::invalid_params(api_error_cause(&message).to_string(), None)
        }
        // The DEDICATED wire refusal (the 400 whose code is
        // `DATA_ARTIFACT_REFUSAL_CODE`): the refusal's own words are the message —
        // the SQL wrapper's vocabulary or the enforcing-shape verdict's detail, never
        // the catch-all.
        ClientError::DataArtifactRefusal { message } => {
            rmcp::ErrorData::invalid_params(message, None)
        }
        other => rmcp::ErrorData::internal_error(format!("{action}: {other}"), None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every refusal names this tool's inputs and never the route's query parameters. FAILS IF
    /// a variant is worded with `after_created`/`after_id`, or is the refusal's own (route) text.
    #[test]
    fn every_refusal_names_the_inputs_not_the_query_parameters() {
        let over = MAX_ARTIFACT_PAGE_ROWS + 1;
        let cases: [(ArtifactPageRefusal, &[&str]); 5] = [
            (ArtifactPageRefusal::LimitZero, &["`limit`"]),
            (
                ArtifactPageRefusal::LimitAboveCeiling { limit: over },
                &["`limit`", "`next`", "`after`"],
            ),
            (ArtifactPageRefusal::AfterIncomplete, &["`after`"]),
            (
                ArtifactPageRefusal::AfterWithoutLimit,
                &["`after`", "`limit`"],
            ),
            (
                ArtifactPageRefusal::OrderWithoutLimit,
                &["`order`", "`limit`"],
            ),
        ];
        for (refusal, inputs) in cases {
            let said = refusal_in_inputs(refusal);
            for input in inputs {
                assert!(
                    said.contains(input),
                    "{refusal:?} must name {input}: {said}"
                );
            }
            for route_name in ["after_created", "after_id"] {
                assert!(
                    !said.contains(route_name),
                    "{refusal:?} names the route's `{route_name}`: {said}"
                );
            }
            // `LimitZero` names only `limit`, the same word at the route and here, so its words
            // may be the route's; every other variant names an input the route spells differently.
            if !matches!(refusal, ArtifactPageRefusal::LimitZero) {
                assert_ne!(said, refusal.to_string(), "{refusal:?} is the route's text");
            }
        }
    }

    /// A refused paging input answers `invalid_params` in this tool's words. FAILS IF
    /// `list_request` passes the route's text through instead of `refusal_in_inputs`.
    #[test]
    fn list_request_refuses_in_the_tools_words() {
        let input: ListArtifactsInput = serde_json::from_value(serde_json::json!({
            "resource_id": "unused",
            "order": "desc",
        }))
        .expect("input deserializes");
        let err = list_request(&input).expect_err("order without limit");
        assert_eq!(err.code, rmcp::model::ErrorCode::INVALID_PARAMS);
        assert_eq!(
            err.message.as_ref(),
            refusal_in_inputs(ArtifactPageRefusal::OrderWithoutLimit)
        );
    }
}
