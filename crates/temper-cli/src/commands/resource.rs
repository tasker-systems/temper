use temper_core::types::query::id_set::MAX_ID_SET_IDS;
use temper_core::types::resource_view::{ResourceSection, SectionSet};
use temper_workflow::schema;

use crate::commands::resource_sections;
use crate::config::Config;
use crate::error::{Result, TemperError};
use crate::output;
use crate::vault;

/// Flat result emitted by `temper resource create`.
///
/// `ResourceView` is flattened so all wire-type fields appear at the top level
/// alongside `status`. Breaking change (Task 9): replaces the 7-variant
/// per-doctype JSON shape map (Task/Goal/Session/Research/Concept/Decision/default).
#[derive(Debug, serde::Serialize)]
pub(crate) struct CreateActionResult {
    pub status: &'static str,
    #[serde(flatten)]
    pub resource: temper_core::types::resource_view::ResourceView,
    /// Targets of the `derived_from` edges asserted by `--sources-as-edges`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub edges_asserted: Vec<uuid::Uuid>,
    /// Sources whose edge assert failed. The resource exists; re-assert with
    /// `temper edge assert` (idempotent) rather than re-running the create.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub edges_failed: Vec<uuid::Uuid>,
    /// What `--preserve-source` did: the blob id + the derivation-source edge handle.
    /// Absent when the flag was not given or the preserve hook warned out.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preserved_source: Option<PreservedSourceOutcome>,
    /// What `--task` did. Present whenever `--task` was given, so a caller reading the JSON can
    /// tell a landed link from a skipped one; absent when the flag was not given.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task_link: Option<TaskLinkOutcome>,
}

/// The session→task link's outcome, as `create`'s JSON reports it under `task_link`.
///
/// Every variant carries `requested`, the `--task` value exactly as given. Only `linked` means the
/// `advances` edge exists; every other status means the session was created without it, and
/// `detail` says why.
#[derive(Debug, serde::Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub(crate) enum TaskLinkOutcome {
    /// The `advances` edge session → task was asserted.
    Linked {
        requested: String,
        task_id: uuid::Uuid,
        task_ref: String,
        edge_handle: uuid::Uuid,
    },
    /// No task matched `requested`: no task has that id, or none in the session's context has
    /// that slug, slug suffix or seq number.
    NotFound { requested: String, detail: String },
    /// The lookup itself failed: an ambiguous suffix, a ref naming a non-task, or an API error.
    LookupFailed { requested: String, detail: String },
    /// The task was found but the edge assert failed. Re-assert with `temper edge assert`.
    AssertFailed {
        requested: String,
        task_id: uuid::Uuid,
        task_ref: String,
        detail: String,
    },
}

/// The blob + edge a successful `--preserve-source` created.
#[derive(Debug, serde::Serialize)]
pub(crate) struct PreservedSourceOutcome {
    pub blob_id: uuid::Uuid,
    /// The `derivation_source` edge (resource → blob) — fold it with
    /// `temper edge fold` if the provenance is retracted.
    pub edge_handle: uuid::Uuid,
}

/// Flat result emitted by `temper resource update`.
#[derive(Debug, serde::Serialize)]
pub(crate) struct UpdateActionResult {
    pub status: &'static str,
    #[serde(flatten)]
    pub resource: temper_core::types::resource_view::ResourceView,
    /// The edges the reference flags (`--relates-to`, `--depends-on`, …) asserted. Absent when
    /// no reference flag was given.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub edges_asserted: Vec<AssertedReferenceEdge>,
}

/// One edge a reference flag on `resource update` asserted.
#[derive(Debug, serde::Serialize)]
pub(crate) struct AssertedReferenceEdge {
    /// The relation's label, which is also the open-tier key the flag writes (`relates_to`, …).
    pub label: &'static str,
    pub target: temper_core::types::ids::ResourceId,
    pub edge_handle: uuid::Uuid,
}

/// Result emitted by `temper resource delete`.
///
/// `id` is omitted: `delete_resource` returns `CommandOutput<()>` — the
/// backend does not surface the deleted row, so there is no id in scope
/// at the call site without an extra round-trip.
#[derive(Debug, serde::Serialize)]
pub(crate) struct DeleteActionResult {
    pub status: &'static str,
    pub slug: String,
    pub doc_type: String,
}

/// Result emitted by `temper resource show --edges`. Groups graph edges by
/// direction and routes through `render()` for consistent json|toon output.
#[derive(Debug, serde::Serialize)]
pub(crate) struct EdgesReport {
    pub outgoing: Vec<temper_workflow::types::graph::GraphEdgeRow>,
    pub incoming: Vec<temper_workflow::types::graph::GraphEdgeRow>,
}

/// Insert a derived `ref` key (the decorated, self-resolving identifier)
/// into a serialized resource row, computed from its id + `title`. The
/// `ref` is render-time only — never persisted, never on the wire type.
/// Reads the anchor id from `id` (ResourceView) OR `resource_id`
/// (UnifiedSearchResultRow, which still
/// anchors on the longer name). Both branches are live — do not collapse them.
/// No-op if the id is absent or unparseable.
///
/// Also injects `context_ref` — the decorated home-context ref
/// (`{context_owner_ref}/{context_slug}`) — when both fields are present
/// on the row. This lets agents and UIs address the resource's home
/// context without a second round-trip.
pub(crate) fn inject_ref(row: &mut serde_json::Value) {
    let id = row
        .get("id")
        .or_else(|| row.get("resource_id"))
        .and_then(|v| v.as_str());
    let Some(id) = id else { return };
    // A row carrying no `title` cannot form the decorated half of a ref. No read path emits
    // one today (the retired `--meta-only` projection was the one that did), so this arm is
    // a guard rather than a live case. It used to default the title to `""` and
    // emit `-<uuid>`: a malformed ref that resolved only by accident (resolution is
    // trailing-UUID-only) and that made the meta projection disagree with the full `show`
    // on the value of `ref`. Emit nothing instead; a bare UUID is itself a valid ref.
    let Some(title) = row.get("title").and_then(|v| v.as_str()) else {
        return;
    };
    if let Ok(uuid) = uuid::Uuid::parse_str(id) {
        let decorated = temper_workflow::operations::decorated_ref(
            title,
            temper_core::types::ids::ResourceId(uuid),
        );
        if let Some(obj) = row.as_object_mut() {
            obj.insert("ref".to_string(), serde_json::Value::String(decorated));

            // Inject context_ref alongside ref when the row carries the raw ingredients.
            let ctx_owner_ref = obj
                .get("context_owner_ref")
                .and_then(|v| v.as_str())
                .map(str::to_owned);
            let ctx_slug = obj
                .get("context_slug")
                .and_then(|v| v.as_str())
                .map(str::to_owned);
            if let (Some(owner_ref), Some(slug)) = (ctx_owner_ref, ctx_slug) {
                let context_ref = format!("{owner_ref}/{slug}");
                obj.insert(
                    "context_ref".to_string(),
                    serde_json::Value::String(context_ref),
                );
            }
        }
    }
}

/// Render a create/update action result with its decorated `ref` injected, the way
/// `list`/`show`/`search` rows carry one.
///
/// `create` and `update` used to serialize their typed result struct directly, so they were
/// the only resource-returning commands whose output had no `ref` — an agent that had just
/// made a resource needed a second round-trip to address it. The result is serialized to a
/// `Value` first (as `list` does), `inject_ref` decorates it, and the whole thing renders as
/// exactly one document.
fn render_action_result_with_ref<T: serde::Serialize>(
    result: &T,
    fmt: crate::format::OutputFormat,
) -> Result<String> {
    let mut value = serde_json::to_value(result)
        .map_err(|e| TemperError::Api(format!("action result serialize: {e}")))?;
    inject_ref(&mut value);
    crate::format::render(&value, fmt)
}

/// Insert a derived `ref` key into a serialized cogmap row (`CogmapRow`), computed from `id` + `name`
/// via `decorated_ref` (`sluggify(name)-<uuid>`). Render-time only — never persisted, never on the
/// wire type. No-op if `id`/`name` are absent or `id` is unparseable. Cogmap refs resolve
/// trailing-UUID-only, so the slug half is a copy-pasteable, self-documenting decoration.
pub(crate) fn inject_cogmap_ref(row: &mut serde_json::Value) {
    if let Some(obj) = row.as_object_mut() {
        let id = obj.get("id").and_then(|v| v.as_str()).map(str::to_owned);
        let name = obj.get("name").and_then(|v| v.as_str()).map(str::to_owned);
        if let (Some(id), Some(name)) = (id, name) {
            if let Ok(uuid) = uuid::Uuid::parse_str(&id) {
                let decorated = temper_workflow::operations::decorated_ref(
                    &name,
                    temper_core::types::ids::ResourceId(uuid),
                );
                obj.insert("ref".to_string(), serde_json::Value::String(decorated));
            }
        }
    }
}

/// Insert a derived `ref` key into a serialized context row
/// (`ContextRow` / `ContextRowWithCounts`), computed from `owner_ref` + `slug`.
/// The `ref` is render-time only — never persisted, never on the wire type.
/// No-op if `owner_ref` or `slug` are absent from the row.
pub(crate) fn inject_context_ref(row: &mut serde_json::Value) {
    if let Some(obj) = row.as_object_mut() {
        let owner_ref = obj
            .get("owner_ref")
            .and_then(|v| v.as_str())
            .map(str::to_owned);
        let slug = obj.get("slug").and_then(|v| v.as_str()).map(str::to_owned);
        if let (Some(owner_ref), Some(slug)) = (owner_ref, slug) {
            let decorated = format!("{owner_ref}/{slug}");
            obj.insert("ref".to_string(), serde_json::Value::String(decorated));
        }
    }
}

/// Resolve `--from <path|url>` into a body string via kreuzberg extraction.
///
/// Returns `Some(body)` if `from` is set; `None` if `from` is `None`. Errors
/// when `from` conflicts with `--body` or with a genuinely piped stdin body,
/// when the path does not exist, or when extraction fails.
///
/// **Stdin gate (issue #420 item 1).** A non-TTY stdin is *not* on its own a
/// conflict — every agent harness, CI job, and `< /dev/null` invocation has one,
/// which is exactly where `--from` is most useful. The gate fires only when stdin
/// actually carries a body: the readiness probe short-circuits an open-but-idle
/// pipe (poll times out → no read), and an at-EOF stdin (`< /dev/null`) reads to
/// empty → no conflict. Only real piped bytes (`cat foo | temper … --from bar`)
/// error. `--from` wins regardless, so the drained stdin is discarded either way.
///
/// URL detection: strings with `http://` or `https://` prefix are fetched to a
/// tempfile first, then extracted. A `file://` URI is decoded to a local path
/// (`resolve_from_local_path`) and read like any other local file. Everything
/// else is treated as a plain local path.
async fn resolve_from_input<R: std::io::Read>(
    from: Option<&str>,
    body_flag: Option<&str>,
    stdin_is_tty: bool,
    mut stdin_reader: R,
    stdin_ready: impl FnOnce() -> bool,
) -> Result<Option<String>> {
    let Some(from) = from else { return Ok(None) };

    if body_flag.is_some() {
        return Err(TemperError::Config(
            "--from cannot be combined with --body".to_string(),
        ));
    }
    // Only a non-TTY stdin that actually has bytes ready is a real `--body`-vs-`--from`
    // collision. Probe first (idle-open pipe → not ready → never read → no hang), then read
    // (EOF/`< /dev/null` → empty → not a conflict). See the doc comment above.
    if !stdin_is_tty && stdin_ready() {
        let mut buf = String::new();
        stdin_reader
            .read_to_string(&mut buf)
            .map_err(|e| TemperError::Vault(format!("read stdin: {e}")))?;
        if !buf.is_empty() {
            return Err(TemperError::Config(
                "--from cannot be combined with a piped stdin body; pass one or the other"
                    .to_string(),
            ));
        }
    }

    let extracted = if temper_workflow::operations::is_remote_url(from) {
        let (tmp, _name) = crate::actions::ingest::fetch_url_to_tempfile(from).await?;
        crate::extract::extract_to_markdown(tmp.as_ref()).await?
    } else {
        let path = resolve_from_local_path(from)?;
        if !path.exists() {
            return Err(TemperError::Config(format!(
                "--from path does not exist: {}",
                path.display()
            )));
        }
        crate::extract::extract_to_markdown(&path).await?
    };

    // An extractor that finds no text does not error — it returns Ok(""). A scanned or image-only
    // PDF is the common case: structurally valid, opens fine, has no text layer to give.
    //
    // Left alone, that empty string is filtered to None downstream and the backend synthesizes
    // `# {title}` in its place, so the command would exit 0, print a ref, and store a title-only
    // resource with the document silently gone. That is the same class of bug as #420 item 3
    // (a silently-partial ingest), and it is worse than the failure it replaced: before PDF
    // support, this input failed loudly and told you to convert the file.
    //
    // Refuse, the way an explicit empty `--body` already does.
    if extracted.content.trim().is_empty() {
        let remedy = if extracted.mime_type == "application/pdf" {
            "it has no text layer — a scanned or image-only PDF. Run it through OCR first \
             (e.g. `ocrmypdf in.pdf out.pdf`), or pass the text with --body"
        } else {
            "it yielded no text"
        };
        return Err(TemperError::Config(format!(
            "--from extracted no text from '{from}': {remedy}"
        )));
    }

    Ok(Some(extracted.content))
}

/// Resolve the local-file half of `--from` to a filesystem path.
///
/// A plain path is taken verbatim. A `file://` URI is decoded to a local path via the `url` crate —
/// handling percent-escapes (`%20` → space) and the empty/`localhost` authority — so
/// `--from file:///a/b%20c.pdf` "just works" the way passing the plain path does. This is deliberate
/// forgiveness: `file://` is a spelling agents naturally reach for (it is what `--sources` accepts),
/// and a decoded local path is exactly a plain path, so the two converge on one existence-check +
/// extract. A `file://` URI with a non-local authority (`file://otherhost/…`) has no local path and
/// is a hard error rather than a silent wrong target (parse-don't-validate / escalate).
fn resolve_from_local_path(from: &str) -> Result<std::path::PathBuf> {
    if from.starts_with("file://") {
        let url = url::Url::parse(from).map_err(|e| {
            TemperError::Config(format!("--from: invalid file:// URI '{from}': {e}"))
        })?;
        url.to_file_path().map_err(|()| {
            TemperError::Config(format!(
                "--from: '{from}' is not a local file:// path (a remote authority cannot be read); \
                 pass a plain filesystem path"
            ))
        })
    } else {
        Ok(std::path::PathBuf::from(from))
    }
}

/// CLI-derived arguments for `create`. Bundles the domain parameters parsed
/// from the `temper resource create` clap subcommand. `config` stays a
/// separate parameter on `create` — it is infrastructure, not CLI-derived
/// domain data. Field ownership mirrors the clap-destructured values to keep
/// the call site free of extra clones.
#[derive(Debug)]
pub struct CreateResourceArgs<'a> {
    pub doc_type: &'a str,
    pub title: &'a str,
    pub context: Option<&'a str>,
    /// Cognitive-map ref to home the resource in. Mutually exclusive with
    /// `context`; the surface enforces exactly-one.
    pub cogmap: Option<&'a str>,
    pub mode: Option<&'a str>,
    pub effort: Option<&'a str>,
    /// Open (caller-defined) frontmatter as a raw `--open-meta` JSON object
    /// string. Parsed + validated (must be a JSON object) by `parse_open_meta_flag`.
    pub open_meta: Option<&'a str>,
    /// Goal link target ref (`--goal`). When `Some`, resolved via `parse_ref` and
    /// projected to a live `advances`→goal edge on create.
    pub goal: Option<&'a str>,
    /// Session→task link target (session only): the task's ref, bare UUID, title slug,
    /// unambiguous slug suffix or seq number. When `Some`, after the session is created a
    /// session→task `advances` relationship is asserted and its outcome reported as `task_link`.
    pub task: Option<&'a str>,
    pub body_flag: Option<String>,
    pub from: Option<String>,
    /// Provenance source refs (`--sources`) — resolved to `ProvenanceSource::Resource`
    /// via `parse_ref` and attached to the body block. Requires a body.
    pub sources: Vec<String>,
    /// `--sources-as-edges` — also assert a `derived_from` edge to each resource-valued
    /// source, in addition to the block-provenance record. Gated on `sources` by clap
    /// (`requires = "sources"`).
    pub sources_as_edges: bool,
    /// `--no-source` — suppress the `--from <url>` provenance default (issue #352). When a URL
    /// `--from` is given without explicit `--sources`, the resource's `origin_uri` is set to that
    /// URL and the server seeds a Remote block-provenance record from it; this opt-out preserves
    /// the pre-#352 behavior (empty `origin_uri`, no provenance). Clap-exclusive with `sources`.
    pub no_source: bool,
    /// `--preserve-source` — commit the original LOCAL `--from` file as a blob (homed in
    /// the create's own home) and assert a `derivation_source` edge resource → blob, the
    /// `derivation-source-preservable` clause's surface (D3). Gated on `from` by clap.
    /// Fail-fast on non-local `--from` (a URL has no local original to preserve).
    pub preserve_source: bool,
    /// The key the create sends, so a retry that sends it again returns the first write: the
    /// caller's `--idempotency-key`, or the one `main` minted before dispatch. `None` (a caller
    /// other than `main`) lets the create path mint one.
    pub idempotency_key: Option<uuid::Uuid>,
    /// Whether `idempotency_key` is the caller's own. A segmented create that finds an
    /// interrupted attempt saved under another key refuses a key the caller chose, rather than
    /// resuming under the saved one and leaving the caller's key unbound.
    pub idempotency_key_given: bool,
    pub format: crate::format::OutputFormat,
    /// Per-act correlation + authorship for the create act (from `--invocation`/`--confidence`/…).
    pub act: temper_core::types::ActInput,
}

/// Resolve `--sources` values to `ProvenanceSource`s: an http/https URL → `Remote` (external
/// source), any other value → a ref (UUID or decorated) → `Resource`. A value that is neither a URL
/// nor a parseable ref is a hard error — never a silent drop (parse-don't-validate / escalate). The
/// classifier is shared with the MCP surface so both classify identically.
fn resolve_provenance_sources(
    refs: &[String],
) -> Result<Vec<temper_core::types::provenance::ProvenanceSource>> {
    refs.iter()
        .map(|r| temper_workflow::operations::resolve_provenance_source(r))
        .collect()
}

/// The subset of `--sources` that can become `derived_from` graph edges.
///
/// Only `ProvenanceSource::Resource` has a resource target. `Remote` (an external URL)
/// and `Event` (a kb_events id) are recorded as block provenance but have no node to
/// point an edge at, so they are silently skipped rather than erroring — citing a URL
/// alongside two resources is a normal thing to do.
fn source_edge_targets(
    sources: &[temper_core::types::provenance::ProvenanceSource],
) -> Vec<uuid::Uuid> {
    use temper_core::types::provenance::ProvenanceSource;
    sources
        .iter()
        .filter_map(|s| match s {
            ProvenanceSource::Resource(id) => Some(*id),
            ProvenanceSource::Remote(_) | ProvenanceSource::Event(_) => None,
        })
        .collect()
}

/// The anchor set for one asserted edge (D-B4, coarse): every block of the created resource
/// whose attribution names that edge's source — `is_carried` rows included, no cap, no
/// primary-block heuristic. Never computed from parsed bodies; the attribution rows ARE the
/// set. Rows arrive ordered `(block_seq, accretion_seq)`; the anchor address is per BLOCK (one
/// row per (endpoint, block), D-B1), so multiple accretion rows for one (block, source) dedupe
/// to one anchor.
fn anchor_blocks_for_target(
    provenance: &[temper_core::types::provenance::BlockProvenanceRow],
    target: uuid::Uuid,
) -> Vec<uuid::Uuid> {
    let mut blocks = Vec::new();
    for row in provenance {
        if row.source_kind == "resource"
            && row.source_id == target
            && !blocks.contains(&row.block_id)
        {
            blocks.push(row.block_id);
        }
    }
    blocks
}

/// The keyed write's value object — exactly the declared shape
/// `{"endpoint": "source", "address": "<resource-uuid>#<block-uuid>"}`, the created resource
/// being the asserted edge's source side. The shared dispatch's structural validation refuses
/// anything else, so the loop can only author what the write surface admits.
fn anchored_at_values(
    created: uuid::Uuid,
    block: uuid::Uuid,
) -> serde_json::Map<String, serde_json::Value> {
    use temper_core::types::facet_requests::AnchoredAtEndpoint;

    serde_json::json!({
        "endpoint": AnchoredAtEndpoint::Source.as_str(),
        "address": format!("{created}#{block}"),
    })
    .as_object()
    .cloned()
    .expect("a literal object")
}

/// The authoring loop's coarse anchors: for each asserted `derived_from` edge, one `anchored-at`
/// row per block of the created resource whose attribution names that edge's source (`is_carried`
/// included — D-B4). Computed from ONE gated follow-up read of the created resource's per-block
/// provenance (the create response itself carries no block data). Rides the same non-atomic,
/// warn-not-fatal posture as the edge asserts above: every failure warns here and the committed
/// create stands; with the write surface's insert-if-not-live, a retried create's
/// already-asserted anchors ack instead of erroring.
fn write_source_edge_anchors(
    runtime: &tokio::runtime::Runtime,
    client: &temper_client::TemperClient,
    created: uuid::Uuid,
    asserted_edges: &[(uuid::Uuid, uuid::Uuid)],
    act: &temper_core::types::authorship::ActInput,
) {
    use temper_core::types::facet_requests::{EdgeFacetSetRequest, ANCHORED_AT_PROPERTY_KEY};

    if asserted_edges.is_empty() {
        return;
    }
    let provenance = match runtime.block_on(client.resources().provenance(created)) {
        Ok(rows) => rows,
        Err(e) => {
            output::warning(format!(
                "could not read block provenance to anchor the derived_from edges: {e} \
                 (resource created; the edges stand unanchored — add an anchor with \
                 `temper edge facet <edge-handle> --key anchored-at --values <JSON>`)"
            ));
            return;
        }
    };

    for (target, edge_handle) in asserted_edges {
        for block in anchor_blocks_for_target(&provenance, *target) {
            let address = format!("{created}#{block}");
            let req = EdgeFacetSetRequest {
                values: anchored_at_values(created, block),
                property_key: Some(ANCHORED_AT_PROPERTY_KEY.to_string()),
                weight: 1.0,
                act: act.clone(),
            };
            if let Err(e) = runtime.block_on(client.facets().set_on_edge(*edge_handle, &req)) {
                output::warning(format!(
                    "could not anchor derived_from edge to {target} at {address}: {e} \
                     (resource created; the edge stands — re-assert the anchor with \
                     `temper edge facet {edge_handle} --key anchored-at --values \
                     '{{\"endpoint\":\"source\",\"address\":\"{address}\"}}'`)"
                ));
            }
        }
    }
}

/// Derive the created resource's `origin_uri` from `--from` (issue #352). A remote (http/https)
/// `--from` URL becomes the resource's origin — server-side this seeds a Remote block-provenance
/// record when no explicit `--sources` are given, making `create --from <url>` citation-grade by
/// default. A local `--from` path has no external origin (returns `None`), and `--no-source` opts
/// out entirely (preserving the pre-#352 empty-`origin_uri`, no-provenance behavior).
fn origin_uri_from_source(from: Option<&str>, no_source: bool) -> Option<String> {
    if no_source {
        return None;
    }
    from.filter(|f| temper_workflow::operations::is_remote_url(f))
        .map(str::to_owned)
}

/// Create a new resource.
pub fn create(config: &Config, args: CreateResourceArgs<'_>) -> Result<()> {
    let CreateResourceArgs {
        doc_type,
        title,
        context,
        cogmap,
        mode,
        effort,
        open_meta,
        goal,
        task,
        body_flag,
        from,
        sources,
        sources_as_edges,
        no_source,
        preserve_source,
        idempotency_key,
        idempotency_key_given,
        format,
        act,
    } = args;
    use std::io::IsTerminal;

    use temper_workflow::types::ManagedMeta;

    // No client-side doctype check: the server governs, and an unrecognized doctype is a
    // legitimate free string, not a client error.

    // Fail-fast: --task linking is only valid for sessions. The link is a CLI-side act after the
    // create, so this is the door's own flag rule: refuse before any create round-trip.
    if task.is_some() && doc_type != "session" {
        return Err(TemperError::BadRequest(format!(
            "--task linking is only supported for --type session (got --type {doc_type})"
        )));
    }

    // Fail-fast: --preserve-source preserves a LOCAL file's original bytes. A URL --from
    // has no local original to commit (and the body is a text extraction of it, not the
    // bytes), so honoring the flag would silently preserve nothing — refuse up front,
    // before any create, with the remedy in the message.
    let preserve_from_path: Option<String> = match (&from, preserve_source) {
        (Some(src), true) if src.starts_with("http://") || src.starts_with("https://") => {
            return Err(TemperError::BadRequest(
                "--preserve-source preserves a local file's original bytes — a URL --from has \
                 none to commit (the body is its text extraction). Fetch the file locally first, \
                 or drop the flag."
                    .to_string(),
            ));
        }
        (Some(src), true) => Some(src.clone()),
        _ => None,
    };

    // Home resolution — exactly one of --context / --cogmap, a parse error and so the door's. A
    // context ref is sent as written (the server parses and resolves it); a cogmap ref resolves to
    // its trailing UUID here.
    let (home, ctx) = match (context, cogmap) {
        (Some(_), Some(_)) => {
            return Err(TemperError::BadRequest(
                "--context and --cogmap are mutually exclusive; specify exactly one home".into(),
            ));
        }
        (None, None) => {
            return Err(TemperError::Project(
                "no home specified — use --context <ref> (e.g. @me/temper) or --cogmap <ref>"
                    .into(),
            ));
        }
        (Some(context), None) => (
            temper_workflow::shaping::Home::Context(context.to_string()),
            context.to_string(),
        ),
        (None, Some(cogmap)) => {
            // Trailing-UUID-only resolution (no server lookup); the slug half is
            // parsed off and ignored.
            let id = temper_workflow::operations::parse_ref(cogmap)?.0;
            (
                temper_workflow::shaping::Home::Cogmap(id),
                cogmap.to_string(),
            )
        }
    };

    let stdin_is_tty = std::io::stdin().is_terminal();

    // Body resolution — --from wins; fall back to --body flag + stdin pipe.
    let body_opt = resolve_create_body(from.as_deref(), body_flag.as_deref(), stdin_is_tty)?;

    // Parse the optional --open-meta JSON object (the free-form open tier). Its shape, and a null
    // value on a create, are the server's to refuse; only the discouraged-key advice is the CLI's.
    let open_meta_value = open_meta
        .map(|raw| parse_open_meta_flag("--open-meta", raw))
        .transpose()?;
    if let Some(om) = &open_meta_value {
        warn_discouraged_open_meta_keys(om);
    }

    // Resolve --sources refs → provenance records for the body block. A ref that fails to parse is
    // a hard error (escalate, never silently drop). Sources without a body are the server's to
    // refuse.
    let resolved_sources = resolve_provenance_sources(&sources)?;
    let body_content = body_opt.filter(|b| !b.is_empty());

    // `resolved_sources` moves into the create below; `--sources-as-edges` needs its own copy to
    // select edge targets after the create.
    let sources_for_edges = resolved_sources.clone();

    // The preserve hook's act (authorship + correlation) and `--sources-as-edges`' asserts ride the
    // same act as the create.
    let act_for_preserve = act.clone();
    let act_for_edges = act.clone();

    // Resolve --goal ref → goal resource id (trailing-UUID-only, like `edge assert`); the server
    // projects the live `advances`→goal edge after create. An unparseable ref is a hard error.
    let goal_resolved = goal
        .map(temper_workflow::operations::parse_ref)
        .transpose()?;

    // The create, as every door expresses it: `temper_workflow::shaping` owns its defaults (no
    // body sends none; an absent origin is empty; an idempotency key is minted when none is given)
    // and the server judges it. From `main` the key is always given: `--idempotency-key`, or the
    // one `reconcile_hint::pin_create_idempotency_key` minted so a network error can name it.
    // The preserve hook below homes its blob where the create lands; the home itself moves into
    // the create.
    let home_table = match home {
        temper_workflow::shaping::Home::Context(_) => crate::cli::CliHomeTable::Context,
        temper_workflow::shaping::Home::Cogmap(_) => crate::cli::CliHomeTable::Cogmap,
    };
    let input = temper_workflow::shaping::CreateInput {
        title: title.to_string(),
        doc_type: doc_type.to_string(),
        home,
        content: body_content,
        sources: resolved_sources,
        managed_meta: Some(ManagedMeta {
            mode: mode.map(String::from),
            effort: effort.map(String::from),
            ..ManagedMeta::default()
        }),
        open_meta: open_meta_value,
        goal: goal_resolved.map(uuid::Uuid::from),
        // A URL `--from` becomes the resource's origin; the server seeds a Remote block-provenance
        // record from it when no explicit `--sources` were given. `--no-source` and a local-path
        // `--from` leave it unset.
        origin_uri: origin_uri_from_source(from.as_deref(), no_source),
        idempotency_key,
        act,
    };

    // Acquire the client and dispatch the create. A body over `SEGMENT_BUDGET_BYTES` streams
    // through the segmented ingest endpoints (`actions::ingest::run_segmented_create`);
    // everything at or under the budget takes the one-shot `resource_write::create`
    // (`actions::ingest::ingest_mode` is the seam that decides). A no-embed build falls through to
    // `resource_write::create`, which refuses with "cloud mode requires --features embed".
    let (runtime, client) = crate::actions::resource_write::connect()?;

    #[cfg(feature = "embed")]
    let created_resource = {
        let body_len = input.content.as_ref().map(String::len).unwrap_or(0);
        let budget = temper_ingest::stream::SEGMENT_BUDGET_BYTES;
        if crate::actions::ingest::ingest_mode(body_len, budget)
            == crate::actions::ingest::IngestMode::Segmented
        {
            let params = crate::actions::ingest::SegmentedCreateParams {
                client: &client,
                vault_root: &config.vault_root,
                input: &input,
                budget,
                key_given: idempotency_key_given,
            };
            runtime.block_on(crate::actions::ingest::run_segmented_create(params))?
        } else {
            runtime.block_on(crate::actions::resource_write::create(&client, input))?
        }
    };
    #[cfg(not(feature = "embed"))]
    let created_resource: temper_core::types::resource_view::ResourceView =
        runtime.block_on(crate::actions::resource_write::create(&client, input))?;

    // Projection refresh: write the new resource to its canonical
    // projection path so the local copy reflects server state at once.
    // Best-effort — a projection write failure must not fail the create.
    if let Err(e) = runtime.block_on(async {
        let me = crate::projection::self_owner_ref(&client).await;
        crate::projection::write_resource_file(
            &client,
            &config.vault_root,
            &created_resource,
            me.as_deref(),
        )
        .await
    }) {
        output::warning(format!("could not write projection file: {e}"));
    }

    // Session→task linking. Only reached for sessions (validated fail-fast
    // above). The session resource is already created; the link is a best-
    // effort tail — an unknown task warns and skips rather than failing the
    // (already-committed) create, and the outcome rides the JSON as `task_link`.
    let task_link = task.map(|task_needle| {
        link_session_to_task(
            config,
            &runtime,
            &client,
            &ctx,
            created_resource.id,
            task_needle,
        )
    });

    // `--sources-as-edges`: one `derived_from` edge per resource-valued source.
    //
    // Deliberately NOT atomic and deliberately NOT fatal. The create has already
    // committed, and a re-run converges on it only when it re-sends this invocation's
    // idempotency key, so failing here would push an author toward a re-run that
    // duplicates the node. `relationship_assert` upserts on the active-edge invariant, so a failed
    // edge is safely re-assertable with `temper edge assert`. Mirrors `link_session_to_task`.
    let (edges_asserted, edges_failed) = if sources_as_edges {
        use temper_core::types::relationship_requests::AssertRelationshipRequest;
        // Structural triple for the frontmatter `derived_from` relation — sourced from
        // the one legacy-mapping table so the CLI never restates it by hand.
        let (edge_kind, polarity, label) =
            temper_workflow::types::graph::EdgeType::DerivedFrom.legacy_mapping();

        let targets = source_edge_targets(&sources_for_edges);
        // (target, edge handle) — the handle feeds the anchor phase below.
        let mut asserted_edges = Vec::new();
        let mut asserted = Vec::new();
        let mut failed = Vec::new();

        for target in targets {
            let req = AssertRelationshipRequest {
                source: created_resource.id,
                target: temper_core::types::ids::ResourceId::from(target),
                target_table: Default::default(),
                edge_kind,
                polarity,
                label: label.to_string(),
                weight: 1.0,
                act: act_for_edges.clone(),
            };
            let outcome = runtime.block_on(client.relationships().assert(&req));
            match outcome {
                Ok(ack) => {
                    asserted_edges.push((target, ack.edge_handle));
                    asserted.push(target);
                }
                Err(e) => {
                    output::warning(format!(
                        "could not assert derived_from edge to {target}: {e} \
                         (resource created; re-run `temper edge assert` — it is idempotent)"
                    ));
                    failed.push(target);
                }
            }
        }

        // The loop's coarse anchors (one `anchored-at` row per asserted edge per block
        // carrying that source's attribution) — same posture, computed below from one gated
        // follow-up read.
        write_source_edge_anchors(
            &runtime,
            &client,
            created_resource.id.0,
            &asserted_edges,
            &act_for_edges,
        );

        (asserted, failed)
    } else {
        (Vec::new(), Vec::new())
    };

    // `--preserve-source`: commit the original file as a blob + assert the
    // `derivation_source` edge (resource → blob), the CLI-native-ingest face of
    // `derivation-source-preservable` (D3). Same not-atomic, warn-not-fatal posture as
    // `--sources-as-edges`: the create is committed (re-runnable only with its key), the
    // blob commit is a content-addressed get-or-create (re-running converges on the same blob), and
    // the edge re-asserts idempotently. The blob homes in the CREATE's own home — the
    // file's provenance lives where the resource does (blob-visibility-self-contained
    // then keeps the two readable by the same audience).
    let preserved_source: Option<PreservedSourceOutcome> = match preserve_from_path {
        None => None,
        Some(src_path) => {
            let attempt: Result<PreservedSourceOutcome> = runtime.block_on(async {
                // The blob's home is the create's home, resolved the way the blob put
                // resolves one: a context ref needs the caller's context list (the
                // create threads the ref server-side, so no UUID is in hand), a cogmap
                // home is already trailing-UUID.
                let resolved =
                    crate::actions::blob::resolve_home(&client, &ctx, home_table).await?;
                let params = crate::actions::blob::prepare_put(&src_path, None, None)?;
                let committed =
                    crate::actions::blob::put(&client, resolved, &params, |_, _, _| {}).await?;

                // The edge: resource → blob, `derivation_source` — "this resource was
                // derived from that file". Express kind, forward polarity (the
                // leaf-attribute shape every provenance label rides).
                let req = temper_core::types::blob::BlobRelationAssertRequest {
                    direction: temper_core::types::blob::BlobRelationDirection::BlobAsTarget,
                    peer_table: "kb_resources".to_string(),
                    peer_id: created_resource.id.0,
                    edge_kind: temper_core::types::graph::EdgeKind::Express,
                    polarity: temper_core::types::graph::Polarity::Forward,
                    label: "derivation_source".to_string(),
                    weight: 1.0,
                    act: act_for_preserve.clone(),
                };
                let ack = client
                    .blobs()
                    .relate(committed.blob_id.0, &req)
                    .await
                    .map_err(crate::actions::runtime::client_err_to_temper)?;
                Ok(PreservedSourceOutcome {
                    blob_id: committed.blob_id.0,
                    edge_handle: ack.edge_handle,
                })
            });
            match attempt {
                Ok(outcome) => Some(outcome),
                Err(e) => {
                    output::warning(format!(
                        "could not preserve the source file as a blob: {e} (resource created; \
                         re-commit with `temper blob put --home {ctx}` — commit is a \
                         content-addressed get-or-create, then relate with `temper blob relate`)"
                    ));
                    None
                }
            }
        }
    };

    let result = CreateActionResult {
        status: "ok",
        resource: created_resource,
        edges_asserted,
        edges_failed,
        preserved_source,
        task_link,
    };
    let rendered = render_action_result_with_ref(&result, format)?;
    crate::output::plain(rendered);
    Ok(())
}

/// Resolve the create body: `--from <path|url>` wins (extracted via a
/// dedicated tokio runtime — kreuzberg operates locally), falling back to
/// the `--body` flag plus stdin pipe. `--from` is mutually exclusive with
/// `--body`/piped stdin; that conflict is enforced by `resolve_from_input`.
fn resolve_create_body(
    from: Option<&str>,
    body_flag: Option<&str>,
    stdin_is_tty: bool,
) -> Result<Option<String>> {
    let from_body: Option<String> = if from.is_some() {
        let rt = tokio::runtime::Runtime::new()
            .map_err(|e| TemperError::Api(format!("tokio runtime: {e}")))?;
        rt.block_on(resolve_from_input(
            from,
            body_flag,
            stdin_is_tty,
            std::io::stdin(),
            crate::actions::body_source::stdin_has_input_within,
        ))?
    } else {
        None
    };

    if from_body.is_some() {
        Ok(from_body)
    } else {
        crate::actions::body_source::resolve_body_source(
            body_flag,
            stdin_is_tty,
            std::io::stdin(),
            crate::actions::body_source::stdin_has_input_within,
        )
    }
}

/// Assert the session→task `advances` link after a session create, and report what happened.
///
/// Best-effort: the session is already committed, so every failure mode
/// (unknown/ambiguous/errored task lookup, or a failed assert) warns on stderr and
/// returns its [`TaskLinkOutcome`] rather than failing the create. `find_task` owns
/// its own runtime via `with_client`, so it is called outside `runtime`.
fn link_session_to_task(
    config: &Config,
    runtime: &tokio::runtime::Runtime,
    client: &temper_client::TemperClient,
    ctx: &str,
    session_id: temper_core::types::ids::ResourceId,
    task_needle: &str,
) -> TaskLinkOutcome {
    let requested = task_needle.to_string();
    let task_info = match crate::actions::task::find_task(config, task_needle, Some(ctx)) {
        Ok(Some(task_info)) => task_info,
        Ok(None) => {
            tracing::warn!(
                task = task_needle,
                "task not found for session link; skipping relationship assert"
            );
            return TaskLinkOutcome::NotFound {
                detail: format!(
                    "no task matched '{task_needle}' (by id, or by slug, slug suffix or seq \
                     number in {ctx}); session created without a task link"
                ),
                requested,
            };
        }
        Err(e) => {
            tracing::warn!(
                task = task_needle,
                error = %e,
                "task lookup failed for session link; skipping relationship assert"
            );
            return TaskLinkOutcome::LookupFailed {
                detail: format!("{e}; session created without a task link"),
                requested,
            };
        }
    };

    use temper_core::types::graph::{EdgeKind, Polarity};
    use temper_core::types::relationship_requests::AssertRelationshipRequest;

    // Edge addressing is id-based: `find_task` carried the task's resource id, so the
    // link asserts by that held id directly — no slug→id round-trip.
    let task_id = task_info.id;
    let task_ref = temper_workflow::operations::decorated_ref(&task_info.title, task_id);
    let result = runtime.block_on(async {
        let req = AssertRelationshipRequest {
            source: session_id,
            target: task_id,
            target_table: Default::default(),
            edge_kind: EdgeKind::LeadsTo,
            polarity: Polarity::Forward,
            label: "advances".to_string(),
            weight: 1.0,
            // System-driven link (not a caller-authored act): empty act context.
            act: Default::default(),
        };
        client
            .relationships()
            .assert(&req)
            .await
            .map_err(crate::actions::runtime::client_err_to_temper)
    });
    match result {
        // stderr: a best-effort tail note on a create whose payload is the created
        // resource. On stdout it followed that document and broke `--format json`.
        Ok(ack) => {
            output::success_err(format!("Linked session → task {task_ref}"));
            TaskLinkOutcome::Linked {
                requested,
                task_id: task_id.0,
                task_ref,
                edge_handle: ack.edge_handle,
            }
        }
        Err(e) => {
            tracing::warn!(
                task = task_needle,
                error = %e,
                "session→task assert failed; session created without link"
            );
            TaskLinkOutcome::AssertFailed {
                requested,
                task_id: task_id.0,
                detail: format!(
                    "{e}; session created without a task link — re-assert with `temper edge \
                     assert` (idempotent)"
                ),
                task_ref,
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Cloud-only resource list pipeline
// ---------------------------------------------------------------------------

/// Parameters for the public `show` command, bundled to keep the CLI entry
/// signature compact (and clippy happy).
#[derive(Debug, Clone, Copy)]
pub struct ShowParams<'a> {
    pub r#ref: &'a str,
    pub format: crate::format::OutputFormat,
    pub edges: bool,
    pub lineage: bool,
    pub provenance: bool,
    /// `--with <section>[,…]`: sections to add on top of [`resource_sections::show_defaults`].
    pub with: &'a [String],
    /// `--without <section>[,…]`: sections to drop. A section named in both is a hard error.
    pub without: &'a [String],
    pub fields: &'a [String],
}

/// Parameters for the public `list` command, bundled to keep the CLI entry
/// signature compact (and clippy happy).
#[derive(Debug, Clone, Copy)]
pub struct ListParams<'a> {
    /// `--type`: optional. `None` lists across every doc type. It was mandatory until the
    /// tag filter landed, which made it untenable: tags span 14 doc types in production, so
    /// forcing a type meant enumerating one axis took 14 calls plus prior knowledge of which
    /// types exist — a client-side scan wearing a filter's clothes. The API and MCP had
    /// always taken `doc_type_name` as optional; this closes the gap rather than opening one.
    pub doc_type: Option<&'a str>,
    /// `--tag` (repeatable): resources carrying EVERY listed tag (AND), matched exactly and
    /// case-insensitively. Empty = no tag filter. Joined to the CSV the list endpoint's
    /// `tags` query param expects. Deliberately NOT doc-type-scoped — see `doc_type`.
    pub tag: &'a [String],
    pub context: Option<&'a str>,
    /// `--cogmap` (repeatable): scope to resources homed in these cognitive maps (UUID or decorated
    /// refs). Mutually exclusive with `context`. Empty = no cogmap filter.
    pub cogmap: &'a [String],
    /// `--ids` (repeatable or comma-separated): list these resources by id (UUID or decorated
    /// refs). Composes with every other filter. Empty = no id filter.
    pub ids: &'a [String],
    pub limit: Option<usize>,
    /// `--all`: return every matching row (no page cap). Overrides `limit`
    /// (clap makes the two mutually exclusive, so both are never set together).
    pub all: bool,
    /// `--offset`: skip the first N matching rows (pagination).
    pub offset: Option<usize>,
    /// `--page`: the same axis counted in pages, 1-indexed. Clap makes it mutually
    /// exclusive with both `offset` and `all`, so at most one of the two is ever set and
    /// a paged call always has a page size to count in.
    pub page: Option<usize>,
    /// `--sort <field>[:asc|desc]`. Parsed by `parse_sort_arg`; `None` keeps
    /// the default `updated:desc`.
    pub sort: Option<&'a str>,
    /// `--title-contains`: case-insensitive title substring filter (the list
    /// `q`, a trivial `ILIKE` — full text/vector search is `temper search`).
    pub title_contains: Option<&'a str>,
    pub stage: Option<&'a str>,
    pub goal: Option<&'a str>,
    pub status: Option<&'a str>,
    pub format: crate::format::OutputFormat,
    /// `--with <section>[,…]`: sections to fill on every row, on top of
    /// [`resource_sections::list_defaults`] (which asks for none). `body` is not offered.
    pub with: &'a [String],
    /// `--without <section>[,…]`: sections to drop. A section named in both is a hard error.
    pub without: &'a [String],
    pub fields: &'a [String],
}

/// The page size `list` uses when neither `--limit` nor `--all` is given.
///
/// **A default, not a cap.** An explicit `--limit` is honoured unchanged and no server-side
/// clamp exists (`crates/temper-api/src/handlers/resources.rs`), so this number bounds only
/// the call that asked for nothing. Kept small enough to be cheap, large enough that the
/// common case fits — and the `total`/`returned`/`truncated` trio makes any page
/// self-evident, so an agent never has to guess whether it saw the whole set.
///
/// **The one default.** There used to be a second, `DEFAULT_META_LIST_LIMIT = 50`, on the
/// `--meta-only` path, justified by meta rows being cheaper. That justification died with the
/// row types: `list` and `list --with open-meta` return the same `ResourceView`, differing by
/// one optional tier, so two page sizes meant a caller's page silently changed size when they
/// asked for a section. Worse, it is the number `--page` counts in — two defaults would make
/// `--page 3` mean row 40 or row 100 depending on an unrelated flag.
const DEFAULT_LIST_LIMIT: usize = 20;

/// Resolve `--ids` refs (trailing-UUID-only) into the comma-separated UUID string the list
/// endpoint's `ids` query param expects. `None` when no `--ids` was given. A malformed ref, or
/// more than the id-set bound the server enforces, is refused here before the round-trip.
/// Unlike `--cogmap` it composes with `--context`: an id scope is a narrowing, not a home.
fn resolve_ids_csv(refs: &[String]) -> Result<Option<String>> {
    if refs.is_empty() {
        return Ok(None);
    }
    if refs.len() > MAX_ID_SET_IDS {
        return Err(TemperError::BadRequest(format!(
            "--ids may carry at most {MAX_ID_SET_IDS} ids; this carries {}",
            refs.len()
        )));
    }
    let mut ids = Vec::with_capacity(refs.len());
    for r in refs {
        let id = temper_workflow::operations::parse_ref(r)
            .map_err(|e| TemperError::Config(format!("invalid resource ref {r:?}: {e}")))?;
        ids.push(id.0.to_string());
    }
    Ok(Some(ids.join(",")))
}

/// Resolve repeated `--cogmap` refs (trailing-UUID-only) into the comma-separated UUID string the
/// list endpoint's `cogmap_ids` query param expects (the GET can't carry a `Vec`). `None` when no
/// `--cogmap` was given. Guards mutual exclusion with `--context`: a resource has exactly one home,
/// so the two filters could only ever intersect to the empty set — reject before the round-trip.
fn resolve_cogmap_scope_csv(cogmaps: &[String], context: Option<&str>) -> Result<Option<String>> {
    if cogmaps.is_empty() {
        return Ok(None);
    }
    if context.is_some() {
        return Err(TemperError::BadRequest(
            "--context and --cogmap are mutually exclusive; specify at most one home".into(),
        ));
    }
    let mut ids = Vec::with_capacity(cogmaps.len());
    for r in cogmaps {
        let id = temper_workflow::operations::parse_ref(r)
            .map_err(|e| TemperError::Config(format!("invalid cogmap ref {r:?}: {e}")))?;
        ids.push(id.0.to_string());
    }
    Ok(Some(ids.join(",")))
}

/// Refuse a type-scoped filter paired with a `--type` it cannot apply to. Both are sent
/// to the server unconditionally, so "ignored" was never true of any of them — a mismatch is
/// a hard error rather than a hint.
///
/// The guard fires **only when a type was actually named**. With `--type` omitted there is no
/// mismatch to report: `--stage backlog` alone honestly narrows to backlog tasks, because only
/// tasks carry a stage. Refusing that would be inventing a conflict the caller never stated.
/// The refusal exists for `--type goal --stage backlog`, where the caller has named a type the
/// flag demonstrably cannot apply to.
///
/// `--tag` is deliberately absent: tags are not doc-type-scoped (14 doc types carry them in
/// production), so there is no doc type it could mismatch. `--goal` is absent for the same
/// reason: the server matches any resource holding a live `advances`→goal edge, and a goal's
/// `decision` and `evidence` records carry that edge just as its tasks do.
fn check_type_scoped_filters(
    doc_type: Option<&str>,
    stage: Option<&str>,
    status: Option<&str>,
) -> Result<()> {
    let Some(doc_type) = doc_type else {
        return Ok(());
    };
    if stage.is_some() && doc_type != "task" {
        return Err(mismatched_filter_err("--stage", "task", doc_type));
    }
    if status.is_some() && doc_type != "goal" {
        return Err(mismatched_filter_err("--status", "goal", doc_type));
    }
    Ok(())
}

/// Join repeated `--tag` values into the comma-separated string the list endpoint's `tags`
/// query param expects (the GET can't carry a `Vec`, same constraint as `--cogmap`). `None`
/// when no `--tag` was given.
///
/// A tag containing a comma is a hard error rather than a silent split. The transport cannot
/// express it, so `--tag "a,b"` would arrive server-side as two tags and quietly return a
/// different (narrower) set than the caller asked for — the exact shape of defect this filter's
/// goal exists to eliminate. No tag in the corpus contains a comma, so this refuses a value
/// nothing can currently be tagged with; it is a guard against the vocabulary growing one, not
/// a restriction on today's.
fn resolve_tag_csv(tags: &[String]) -> Result<Option<String>> {
    if tags.is_empty() {
        return Ok(None);
    }
    for t in tags {
        if t.contains(',') {
            return Err(TemperError::BadRequest(format!(
                "invalid --tag {t:?}: a tag may not contain a comma (the list filter is \
                 comma-separated over the wire, so it would silently split into two tags)"
            )));
        }
        if t.trim().is_empty() {
            return Err(TemperError::BadRequest(
                "invalid --tag: an empty tag matches nothing; omit the flag instead".into(),
            ));
        }
    }
    Ok(Some(tags.join(",")))
}

/// Parse a `--sort <field>[:asc|desc]` argument into an enum pair. The field
/// half is matched against a small alias set; the direction half is optional
/// and defaults per field (time/seq → desc, textual → asc) so a bare
/// `--sort title` reads alphabetically without the caller spelling out `:asc`.
///
/// A bad field or direction is a hard error (escalate, never silently ignore) —
/// silently mis-sorting a list is exactly the class of footgun this task fixes.
fn parse_sort_arg(
    raw: &str,
) -> Result<(
    temper_workflow::types::resource::ResourceSortField,
    temper_workflow::types::resource::SortOrder,
)> {
    use temper_workflow::types::resource::{ResourceSortField, SortOrder};

    let (field_str, dir_str) = match raw.split_once(':') {
        Some((f, d)) => (f.trim(), Some(d.trim())),
        None => (raw.trim(), None),
    };

    let field = match field_str.to_ascii_lowercase().as_str() {
        "updated" | "updated-at" | "updated_at" => ResourceSortField::Updated,
        "created" | "created-at" | "created_at" => ResourceSortField::Created,
        "title" => ResourceSortField::Title,
        "stage" => ResourceSortField::Stage,
        "seq" => ResourceSortField::Seq,
        "context" | "context-name" | "context_name" => ResourceSortField::ContextName,
        "doctype" | "doc-type" | "doc_type" | "type" => ResourceSortField::DocTypeName,
        other => {
            return Err(TemperError::BadRequest(format!(
                "--sort: unknown field '{other}' \
                 (expected one of: updated, created, title, stage, seq, context, doctype)"
            )));
        }
    };

    let order = match dir_str {
        None => match field {
            // Time and sequence sort newest/highest-first by default. `ChangedByMe` is not
            // parsed above (the CLI has no `changed_by` flag), but it is a time too.
            ResourceSortField::Updated
            | ResourceSortField::Created
            | ResourceSortField::Seq
            | ResourceSortField::ChangedByMe => SortOrder::Desc,
            // Textual fields read most naturally in ascending (A→Z) order.
            ResourceSortField::Title
            | ResourceSortField::Stage
            | ResourceSortField::ContextName
            | ResourceSortField::DocTypeName => SortOrder::Asc,
        },
        Some(d) => match d.to_ascii_lowercase().as_str() {
            "asc" | "ascending" => SortOrder::Asc,
            "desc" | "descending" => SortOrder::Desc,
            other => {
                return Err(TemperError::BadRequest(format!(
                    "--sort: unknown direction '{other}' (expected 'asc' or 'desc')"
                )));
            }
        },
    };

    Ok((field, order))
}

/// Resolve the effective page limit for a list call. `--all` means "no cap"
/// (`None` — the server returns every matching row); otherwise the explicit
/// `--limit`, falling back to [`DEFAULT_LIST_LIMIT`].
///
/// The fallback is read from the constant rather than passed in: a `default` parameter is
/// what let two page sizes exist, and the caller that chose between them is gone.
fn resolve_list_limit(all: bool, limit: Option<usize>) -> Option<i64> {
    if all {
        None
    } else {
        Some(limit.unwrap_or(DEFAULT_LIST_LIMIT) as i64)
    }
}

/// Resolve the row offset a list call starts at, from `--offset` or `--page`.
///
/// `--offset` is passed through; `--page` is 1-indexed and multiplied by the **effective**
/// page size — the explicit `--limit` when there is one, else [`DEFAULT_LIST_LIMIT`]. That
/// is the whole subtlety: resolving `--page` against a hardcoded 20 would make
/// `--page 3 --limit 5` start at row 40 instead of row 10, silently skipping 30 rows and
/// returning a page the caller would have no reason to distrust.
///
/// Clap makes `--page` mutually exclusive with `--offset` and with `--all`, so the two arms
/// cannot both apply and an uncapped page never reaches the multiplication.
fn resolve_list_offset(page: Option<usize>, offset: Option<usize>, limit: Option<usize>) -> usize {
    match page {
        // `saturating_sub`, not `- 1`: clap's `range(1..)` makes page 0 unreachable, and this
        // keeps an unreachable input from being an arithmetic panic rather than encoding a
        // second opinion about what page 0 means.
        Some(page) => page.saturating_sub(1) * limit.unwrap_or(DEFAULT_LIST_LIMIT),
        None => offset.unwrap_or(0),
    }
}

/// Serialize a list response into the envelope the CLI prints: every row decorated with its
/// `ref`, then the optional `--fields` projection applied per row.
///
/// **`returned` and `truncated` are NOT computed here.** They arrive on the wire
/// (`ResourceListResponse`), derived by the server from the page it actually built. The CLI
/// used to inject them — `inject_truncation_signal` recomputed `offset + returned < total`
/// from the serialized JSON — which made the client a second, independent implementation of
/// a rule the server already applies, reachable only through the CLI. MCP callers got
/// neither key. Reading them off the response is what makes the signal a property of the
/// answer rather than of the surface that rendered it.
///
/// Pure, so the rendering half of `list` is testable without a server: `list` itself returns
/// `Result<()>` and prints, so nothing downstream of it can be observed.
fn build_list_envelope(
    response: &temper_workflow::types::resource::ResourceListResponse,
    fields: &[String],
) -> Result<serde_json::Value> {
    let mut envelope = serde_json::to_value(response)
        .map_err(|e| TemperError::Api(format!("list serialize: {e}")))?;

    // Identity-out: every printed row carries its decorated `ref`.
    if let Some(rows) = envelope.get_mut("rows").and_then(|r| r.as_array_mut()) {
        for row in rows.iter_mut() {
            inject_ref(row);
        }
    }

    if !fields.is_empty() {
        let rows = envelope
            .get_mut("rows")
            .ok_or_else(|| TemperError::Api("response missing `rows` envelope key".into()))?
            .take();
        let filtered_rows = temper_core::projection::apply_top_level_filter(rows, fields, "id")
            .map_err(map_projection_error)?;
        envelope["rows"] = filtered_rows;
    }

    Ok(envelope)
}

/// Emit the stderr note shown when a `list` page is truncated. Routed through
/// `output::warning` rather than `output::hint` for *severity*, not for stream
/// choice — both now write to stderr, so neither can corrupt the JSON document
/// an agent parses on stdout. A capped page an agent silently mistakes for the
/// whole set is a wrong answer, not a suggestion. Names the exact escape
/// hatches (`--all`, a bigger `--limit`, `--page`/`--offset`, or narrowing with
/// `--sort`/filters) so an agent self-corrects instead of asserting a set is
/// complete from a capped page.
///
/// Both arguments now come off `ResourceListResponse` rather than being counted from the
/// serialized rows, so the number a human reads and the `truncated` flag an agent reads are
/// the same server-side facts. `returned` is `i64` for that reason — it is the wire field,
/// not a `rows.len()`.
fn warn_truncated(total: i64, returned: i64) {
    output::warning(format!(
        "Showing {returned} of {total} matching results — the list is TRUNCATED. \
         Do not conclude a resource is absent or a set is complete from this page. \
         Re-run with --all (or a larger --limit, or --page/--offset to walk), or narrow \
         with --title-contains/--stage/--sort first."
    ));
}

/// A type-scoped filter was combined with a doc type it cannot apply to.
///
/// These three combinations used to emit a hint saying the filter was "ignored for
/// {type}" — and then send it anyway, so `--type goal --stage backlog` printed
/// *"ignored for goal"* above `total: 0` while 48 goals existed. The word was false in
/// the most expensive direction: a caller reading it attributes the empty page to
/// "nothing matches" rather than to the filter they were told was inert.
///
/// A hard error rather than a genuinely-ignored flag, because silently dropping an
/// explicit filter is the same class of lie one layer over: the caller asked to narrow
/// and got an unnarrowed set back with no way to tell.
fn mismatched_filter_err(flag: &str, only_for: &str, actual: &str) -> TemperError {
    TemperError::Project(format!(
        "{flag} applies only to --type {only_for}, but --type {actual} was given. \
         Drop {flag}, or list --type {only_for}."
    ))
}

/// Send-side half of the `--status` validation.
///
/// The predicate itself is `schema::validate_goal_status` — shared with
/// `substrate_read`'s receive-side check so the two ends cannot disagree about which
/// statuses exist. Checking here as well buys a faster, friendlier failure (no round
/// trip), not a second opinion.
///
/// Rejection is half the fix and the more important half: the defect's signature was
/// *accepting everything* (`--status bogus-value` returned all 43 goals), not returning
/// a wrong subset.
fn validate_status_filter(value: &str) -> Result<()> {
    schema::validate_goal_status(value)
}

/// Build the wire params both list endpoints take from the CLI's own `ListParams`.
///
/// `list` and `list --with open-meta` differ only in their default page cap and the `sections`
/// request, and until 2026-07-29 each carried a character-identical copy of this block. The tag
/// filter had to be added to both — which is exactly the drift the project's "never duplicate
/// filter logic; the two copies will drift" rule names.
///
/// **This is also the only place a `--flag` becomes a wire field, and the only place that is
/// observable from a test.** `list` returns `Result<()>` and prints its rows with `println!`,
/// so nothing downstream can see whether an assignment happened: a
/// `let _ = resolve_tag_csv(params.tag)?;` used to pass the entire suite, for `--tag` and for
/// every sibling filter. `every_list_flag_reaches_its_api_field` fails when any one of them
/// stops landing in its field.
fn list_api_params(
    params: &ListParams<'_>,
    sections: &SectionSet,
) -> Result<temper_workflow::types::resource::ResourceListParams> {
    let (sort, order) = match params.sort {
        Some(raw) => {
            let (f, o) = parse_sort_arg(raw)?;
            (Some(f), Some(o))
        }
        None => (None, None),
    };
    // A by-id read is never cut by the default page: the page holds at least as many rows as
    // ids were asked for. `--all` (no cap) and a larger `--limit` stand.
    let limit = match (
        resolve_list_limit(params.all, params.limit),
        params.ids.len(),
    ) {
        (Some(l), n) if n > 0 => Some(l.max(n as i64)),
        (limit, _) => limit,
    };
    // `--page` counts in the page size actually sent, so a raised by-id page is never overlapped.
    let page_size = if params.ids.is_empty() {
        params.limit
    } else {
        limit.map(|l| l as usize)
    };
    // Resolve --goal ref → goal resource id (trailing-UUID-only); the server filters on the live
    // `advances`→goal edge. An unparseable ref is a hard error (never a silent drop).
    let goal = params
        .goal
        .map(temper_workflow::operations::parse_ref)
        .transpose()?
        .map(uuid::Uuid::from);
    Ok(temper_workflow::types::resource::ResourceListParams {
        doc_type_name: params.doc_type.map(ToString::to_string),
        context_ref: params.context.map(ToString::to_string),
        cogmap_ids: resolve_cogmap_scope_csv(params.cogmap, params.context)?,
        ids: resolve_ids_csv(params.ids)?,
        tags: resolve_tag_csv(params.tag)?,
        stage: params.stage.map(str::to_string),
        status: params.status.map(str::to_string),
        q: params.title_contains.map(str::to_string),
        goal,
        sort,
        order,
        limit,
        offset: Some(resolve_list_offset(params.page, params.offset, page_size) as i64),
        // One envelope either way — the section is what varies, not the row type. Rendered
        // through `SectionSet::to_csv` rather than from a `contains` check per section, so a
        // section added to the vocabulary rides the wire instead of being silently dropped.
        sections: sections.to_csv(),
        ..Default::default()
    })
}

/// List resources of a given type (unified pipeline for all doc types).
///
/// **One path, whatever sections are asked for.** There used to be two — `list` and
/// `list_meta_only` — character-identical but for the client method they called and their
/// default page cap, because `--meta-only` selected a second *response type*. It selects a
/// *part* now (`?sections=open-meta` over the same `ResourceListResponse`), and the second
/// page cap went with it, so the branch has nothing left to branch on.
///
/// The paging state it prints (`returned`, `truncated`, `limit`, `offset`) is read off the
/// response, never recomputed here — see `build_list_envelope`.
pub fn list(_config: &Config, params: ListParams<'_>) -> Result<()> {
    check_type_scoped_filters(params.doc_type, params.stage, params.status)?;

    if let Some(s) = params.stage {
        vault::validate_stage(s)?;
    }
    if let Some(s) = params.status {
        validate_status_filter(s)?;
    }

    let sections = resource_sections::resolve_sections(
        params.with,
        params.without,
        resource_sections::list_defaults(),
    )?;

    use crate::actions::runtime;

    let fmt = params.format;
    let api_params = list_api_params(&params, &sections)?;

    // Cloud-only list: the server query. Any error (network, auth, 4xx/5xx)
    // surfaces as-is — there is no local-scan fallback.
    let response = runtime::with_client(move |client| {
        Box::pin(async move {
            client
                .resources()
                .list(&api_params)
                .await
                .map_err(crate::actions::runtime::client_err_to_temper)
        })
    })?;

    let envelope = build_list_envelope(&response, params.fields)?;

    // When truncated, inject a diagnostics array into the envelope so an agent
    // parsing stdout JSON can detect it without scraping stderr. The stderr
    // warning still fires for TTY/TOON humans.
    let envelope = if response.truncated {
        inject_truncation_diagnostic(envelope, response.total, response.returned)
    } else {
        envelope
    };

    let rendered = crate::format::render(&envelope, fmt)?;
    println!("{rendered}");
    if response.truncated {
        warn_truncated(response.total, response.returned);
    }
    Ok(())
}

/// Inject a `diagnostics` array into a `serde_json::Value` list envelope when
/// the response is truncated. Additive — absent when not truncated, present
/// with one warning entry when it is.
fn inject_truncation_diagnostic(
    mut envelope: serde_json::Value,
    total: i64,
    returned: i64,
) -> serde_json::Value {
    if let Some(obj) = envelope.as_object_mut() {
        obj.insert(
            "diagnostics".to_string(),
            serde_json::json!([{
                "level": "warning",
                "code": "truncated",
                "message": format!(
                    "Showing {returned} of {total} matching results — the list is TRUNCATED. \
                     Do not conclude a resource is absent or a set is complete from this page."
                ),
                "hint": "Re-run with --all (or a larger --limit, or --page/--offset to walk), \
                         or narrow with --title-contains/--stage/--sort first."
            }]),
        );
    }
    envelope
}

/// Reassign a resource's owner via the API (`POST /api/resources/{id}/reassign`).
///
/// Auth is enforced server-side (current owner, or a team admin with reach over
/// the resource + target). The recipient is a bare profile UUID, matching the
/// `team` member commands.
/// `temper resource grant <ref> --to-profile|--to-team <ref> [--read] [--write] [--grant]`.
pub fn grant(
    r#ref: &str,
    to_profile: Option<uuid::Uuid>,
    to_team: Option<String>,
    caps: crate::actions::cogmap::Capabilities,
    fmt: crate::format::OutputFormat,
) -> Result<()> {
    let resource_id = uuid::Uuid::from(temper_workflow::operations::parse_ref(r#ref)?);

    let outcome = crate::actions::runtime::with_client(|client| {
        Box::pin(async move {
            // A team is addressed by ref — a team UUID, a decorated `slug-<uuid>`, or a bare
            // slug — the same resolution `team show`/`context share` use. It is NOT a resource
            // ref, so it does not go through `parse_ref` (that yields a misleading
            // "not a resource ref" error for a valid slug — issue #366).
            let to_team_id = match to_team.as_deref() {
                Some(team) => Some(crate::actions::cogmap::resolve_team_id(client, team).await?),
                None => None,
            };
            let principal = crate::actions::cogmap::resolve_principal(to_profile, to_team_id)?;

            let body = temper_core::types::resource_grant::ResourceGrantBody {
                principal_table: principal.table,
                principal_id: principal.id,
                can_read: caps.read || caps.write || caps.grant_cap,
                can_write: caps.write,
                can_delete: false,
                can_grant: caps.grant_cap,
            };

            client
                .resources()
                .grant(resource_id, &body)
                .await
                .map_err(crate::actions::runtime::client_err_to_temper)
        })
    })?;

    let rendered = crate::format::render(&outcome, fmt)?;
    println!("{rendered}");
    Ok(())
}

/// `temper resource revoke <ref> --from-profile|--from-team <ref>`.
pub fn revoke(
    r#ref: &str,
    from_profile: Option<uuid::Uuid>,
    from_team: Option<String>,
    fmt: crate::format::OutputFormat,
) -> Result<()> {
    let resource_id = uuid::Uuid::from(temper_workflow::operations::parse_ref(r#ref)?);

    let outcome = crate::actions::runtime::with_client(|client| {
        Box::pin(async move {
            // `--from-team` is a team ref (UUID / decorated / bare slug), resolved the same way
            // as everywhere else on the team surface — not the resource-ref parser (issue #366).
            let from_team_id = match from_team.as_deref() {
                Some(team) => Some(crate::actions::cogmap::resolve_team_id(client, team).await?),
                None => None,
            };
            let principal = crate::actions::cogmap::resolve_principal(from_profile, from_team_id)?;

            let body = temper_core::types::resource_grant::ResourceRevokeBody {
                principal_table: principal.table,
                principal_id: principal.id,
            };

            client
                .resources()
                .revoke(resource_id, &body)
                .await
                .map_err(crate::actions::runtime::client_err_to_temper)
        })
    })?;

    let rendered = crate::format::render(&outcome, fmt)?;
    println!("{rendered}");
    Ok(())
}

pub fn reassign(r#ref: &str, to: &str, fmt: crate::format::OutputFormat) -> Result<()> {
    let id = temper_workflow::operations::parse_ref(r#ref)?;
    let to_profile_id = uuid::Uuid::parse_str(to.trim())
        .map_err(|e| TemperError::Api(format!("invalid profile id '{to}': {e}")))?;
    let req = temper_core::types::reassign::ReassignResourceRequest { to_profile_id };
    let ack = crate::actions::runtime::with_client(|client| {
        Box::pin(async move {
            client
                .resources()
                .reassign(uuid::Uuid::from(id), &req)
                .await
                .map_err(crate::actions::runtime::client_err_to_temper)
        })
    })?;
    let rendered = crate::format::render(&ack, fmt)?;
    println!("{rendered}");
    Ok(())
}

/// Delete a resource.
///
/// temper is cloud-only: the server-side soft-delete is the operation;
/// the projection file is removed afterward as a best-effort tail. The
/// API failure surfaces as an error before any local mutation.
///
/// `force` has no wire field and gates no confirmation prompt — cloud delete is
/// non-interactive at the surface.
pub fn delete(
    config: &Config,
    r#ref: &str,
    force: bool,
    act: temper_core::types::ActInput,
    fmt: crate::format::OutputFormat,
) -> Result<()> {
    let id = temper_workflow::operations::parse_ref(r#ref)?;

    // Context-free read: fetch the row by id to learn its doctype + slug (for
    // projection removal + result shape).
    // Only the row is needed here — `get` returns both meta tiers, which delete ignores.
    let row = crate::actions::runtime::with_client(|client| {
        Box::pin(async move {
            client
                .resources()
                .get(uuid::Uuid::from(id), None)
                .await
                .map_err(crate::actions::runtime::client_err_to_temper)
        })
    })
    .map_err(|e| drop_projection_if_erased(&config.vault_root, id, e))?;

    // Delete has no wire field for `force` and the server reads none: it is accepted for the
    // flag's sake only.
    let _ = force;
    let (runtime, client) = crate::actions::resource_write::connect()?;
    runtime.block_on(crate::actions::resource_write::delete(
        &client,
        uuid::Uuid::from(id),
        &act,
    ))?;

    // Projection refresh: remove the resource's projection file. Best-effort
    // — a removal failure must not fail the (already-committed) delete.
    // No identity round-trip here: the remover sweeps every spelling the file
    // could be under, which the uuid in the stem makes unambiguous. Resolving
    // `me` again would add a call that can fail on its own and leave the delete
    // looking in the one directory the writer did not use.
    if let Err(e) = crate::projection::remove_resource_file_for_row(&config.vault_root, &row) {
        output::warning(format!("could not remove projection file: {e}"));
    }

    // The delete answers no row. Emit slug + doc_type from the fetched row (Task 9 flat
    // result shape).
    let result = DeleteActionResult {
        status: "ok",
        slug: crate::actions::ingest::slug_from_title(&row.title),
        doc_type: row.doc_type_name.clone(),
    };
    let rendered = crate::format::render(&result, fmt)?;
    println!("{rendered}");

    Ok(())
}

/// The pre-write GET's error tail for `delete`, `update` and `annotate`: an ERASED answer
/// removes the resource's local projection (as `show_cache` does), and the error passes
/// through unchanged either way, so the user still sees the erasure.
///
/// Only the erasure licenses this. A not-found may be a soft delete, a move, or a resource the
/// caller can no longer read (spec §8), so every other error leaves the file alone. The 410
/// carries the id alone — no row — so the file is found by the uuid its stem carries
/// ([`crate::projection::remove_resource_files_by_id`]); a removal failure is a warning beside
/// the erasure, never a replacement for it.
///
/// The id the remover sweeps for is parsed from the server's sentence, so it is trusted only
/// when it equals `addressed` — the id this command asked about. A `410` naming any other
/// resource is not about this command's file: the error still passes through, the file stays.
fn drop_projection_if_erased(
    vault_root: &std::path::Path,
    addressed: temper_core::types::ids::ResourceId,
    e: TemperError,
) -> TemperError {
    if let TemperError::ResourceErased(id) = &e {
        if *id == addressed {
            let removal = crate::projection::remove_resource_files_by_id(vault_root, *id);
            if removal.removed > 0 {
                output::warning("resource was erased: removed its local copy");
            }
            if let Some(err) = removal.error() {
                output::warning(format!(
                    "resource was erased, but its local copy could not be fully removed: {err}"
                ));
            }
        }
    }
    e
}

/// Fold a resource's metadata, body, and its optional edge/provenance sections into
/// ONE JSON document.
///
/// `show` used to `println!` once per section, so `--edges` emitted two concatenated
/// JSON documents and `--provenance` a third — a single `json.load()` raised
/// `Extra data`. Building the composite here and printing once makes a multi-document
/// JSON response structurally impossible rather than merely test-detectable.
pub(crate) fn build_show_document(
    metadata: serde_json::Value,
    body: Option<&str>,
    edges: Option<EdgesReport>,
    lineage: Option<temper_core::types::lineage::ResourceLineage>,
    provenance: Option<Vec<temper_core::types::provenance::BlockProvenanceRow>>,
) -> Result<serde_json::Value> {
    let mut doc = metadata;
    let obj = doc
        .as_object_mut()
        .ok_or_else(|| TemperError::Api("resource metadata is not a JSON object".to_string()))?;

    // `None` omits the key rather than emitting `""` — the same distinction `ResourceView`
    // draws with `content: Option<String>`, where absent means "not requested" and never
    // "the body is empty". A `--without body` read that emitted `"content": ""` would be
    // indistinguishable from a resource whose body really is empty.
    if let Some(body) = body {
        obj.insert(
            "content".to_string(),
            serde_json::Value::String(body.to_string()),
        );
    }

    if let Some(edges) = edges {
        obj.insert(
            "edges".to_string(),
            serde_json::to_value(edges)
                .map_err(|e| TemperError::Api(format!("edges serialize: {e}")))?,
        );
    }

    if let Some(lineage) = lineage {
        obj.insert(
            "lineage".to_string(),
            serde_json::to_value(lineage)
                .map_err(|e| TemperError::Api(format!("lineage serialize: {e}")))?,
        );
    }

    if let Some(provenance) = provenance {
        obj.insert(
            "provenance".to_string(),
            serde_json::to_value(provenance)
                .map_err(|e| TemperError::Api(format!("provenance serialize: {e}")))?,
        );
    }

    Ok(doc)
}

/// Show a resource's content.
///
/// Cloud-only and context-free: the ref resolves to a `ResourceId`, the view +
/// content are fetched by id (no `resolve_by_uri`, no doctype dispatch — the
/// three former per-doctype shows rendered identically), and the view+body is
/// rendered.
///
/// **`show` touches no file.** It used to refresh the addressed resource's
/// projection file as a side effect, which made a read a write: it created
/// vault directories on a machine that had never run `pull`, and it was the
/// path on which an over-long title's filename hit the filesystem's 255-byte
/// cap. The local projection is now populated by `pull` and maintained only by
/// the commands that themselves mutate the resource (create / update / delete).
/// See `internal/vault-projection-cache-design.md`.
///
/// **Sections decide what is fetched, not just what is printed.** `--without body` skips the
/// body read entirely (the `body` section of the one view call), which is the whole reason the
/// old `--meta-only` was cheap; it is the same saving under a name that composes. `--without open-meta` is a
/// render-time drop rather than a saving, because `GET /api/resources/{id}` carries both tiers
/// unconditionally — one call either way, so there is nothing to skip.
pub fn show(_config: &Config, params: ShowParams<'_>) -> Result<()> {
    let id = temper_workflow::operations::parse_ref(params.r#ref)?;

    let sections = resource_sections::resolve_sections(
        params.with,
        params.without,
        resource_sections::show_defaults(),
    )?;
    let want_body = sections.contains(ResourceSection::Body);

    // [added — 2026-09-24, found in review] The requested sections RIDE the view call: `--with embedding-status`
    // used to parse, print in help, and then silently never be requested. `edges` is
    // excluded — it has its own request and output block here; the `?sections=` parameter
    // is additive onto the open-meta baseline, so what remains lands on the view this
    // command already renders. `body` rides it too (it used to be a second `GET /content`
    // request): the view's `bytes_merkle` and `byte_blocks` are then computed in the statement
    // that read the body, so the printed body and its byte identity describe the same bytes.
    let metadata_sections = SectionSet::from_iter(
        ResourceSection::ALL
            .iter()
            .copied()
            .filter(|s| sections.contains(*s))
            .filter(|s| !matches!(s, ResourceSection::Edges)),
    );

    let (mut metadata, body) = crate::actions::runtime::with_client(move |client| {
        Box::pin(async move {
            // `get` returns a `ResourceView` — the same shape a `list` row is, with the
            // `open-meta` section filled. The tiers are what make a body-less `show` a
            // strict subset of the full one.
            let mut detail = client
                .resources()
                .get(uuid::Uuid::from(id), Some(&metadata_sections))
                .await
                .map_err(crate::actions::runtime::client_err_to_temper)?;

            // The body is printed as its own part, never inside the metadata document.
            let body = if want_body {
                Some(detail.content.take().unwrap_or_default())
            } else {
                None
            };

            let metadata = serde_json::to_value(&detail)
                .map_err(|e| TemperError::Api(format!("metadata serialize: {e}")))?;
            Ok((metadata, body))
        })
    })?;

    inject_ref(&mut metadata);
    if !sections.contains(ResourceSection::OpenMeta) {
        if let Some(obj) = metadata.as_object_mut() {
            obj.remove("open_meta");
        }
    }

    // Fetch every requested section BEFORE rendering: the JSON arm folds them into
    // one document, so nothing may be printed until all of them are in hand.
    //
    // `--edges` is the short spelling of `--with edges`; they are one request, not two, so
    // they OR rather than each triggering a fetch.
    let edges = if params.edges || sections.contains(ResourceSection::Edges) {
        Some(fetch_edges(id)?)
    } else {
        None
    };
    let lineage = if params.lineage {
        Some(fetch_lineage(id)?)
    } else {
        None
    };
    let provenance = if params.provenance {
        Some(fetch_provenance(id)?)
    } else {
        None
    };

    match params.format {
        crate::format::OutputFormat::Json => {
            let doc = build_show_document(metadata, body.as_deref(), edges, lineage, provenance)?;
            let filtered =
                temper_core::projection::apply_top_level_filter(doc, params.fields, "id")
                    .map_err(map_projection_error)?;
            let rendered = crate::format::render(&filtered, params.format)?;
            crate::output::plain(rendered);
        }
        // Toon is the human TTY surface: keep the frontmatter+body document, then append
        // each requested section as its own block. The one-document contract is a JSON
        // (agent-surface) invariant, not a Toon one.
        crate::format::OutputFormat::Toon => {
            let metadata =
                temper_core::projection::apply_top_level_filter(metadata, params.fields, "id")
                    .map_err(map_projection_error)?;
            let rendered = match body.as_deref() {
                Some(body) => crate::format::render_resource_show(&metadata, body, params.format)?,
                None => crate::format::render(&metadata, params.format)?,
            };
            crate::output::plain(rendered);
            if let Some(edges) = edges {
                crate::output::plain(crate::format::render(&edges, params.format)?);
            }
            if let Some(lineage) = lineage {
                crate::output::plain(crate::format::render(&lineage, params.format)?);
            }
            if let Some(provenance) = provenance {
                crate::output::plain(crate::format::render(&provenance, params.format)?);
            }
        }
    }

    Ok(())
}

/// Show a resource's evidential-standing shape.
///
/// Cloud-only and context-free: the ref resolves to a `ResourceId` (trailing-UUID-only,
/// via `parse_ref`, exactly as `show` does), the `StandingShape` is fetched by id from
/// `GET /api/resources/{id}/evidence`, and the whole struct is rendered through the
/// shared `format`/`output` helpers. The struct carries both the shape vector AND the
/// lossy `band` chip, so serializing it whole emits the band alongside the shape (spec
/// §1.1) — never in place of it. An unreadable/absent finding is a NotFound error.
pub fn evidence(_config: &Config, r#ref: &str, format: crate::format::OutputFormat) -> Result<()> {
    use crate::actions::runtime;

    let id = temper_workflow::operations::parse_ref(r#ref)?;

    let shape = runtime::with_client(|client| {
        Box::pin(async move {
            client
                .resources()
                .evidence(uuid::Uuid::from(id))
                .await
                .map_err(crate::actions::runtime::client_err_to_temper)
        })
    })?;

    let rendered = crate::format::render(&shape, format)?;
    crate::output::plain(rendered);
    Ok(())
}

/// Read one content block by address — the three-state resolution (D-D1).
///
/// Cloud-only and context-free: the resource ref resolves trailing-UUID-only via
/// `parse_ref` (exactly as `show` does), the block is fetched from
/// `GET /api/resources/{id}/blocks/{block_id}`, and the `BlockRead` envelope renders
/// through the shared `format`/`output` helpers with its `state` named — `live` or
/// `folded` as data. The `absent` arm (a block that does not exist OR is not visible,
/// indistinguishable by design) is a not-found error, the same face `show` gives a
/// missing resource. A folded envelope names visible successors with their
/// `home_resource_id`; a successor is addressed by the composed form `<home>#<block>`.
pub fn read_block(
    _config: &Config,
    resource_ref: &str,
    block_id: Option<&str>,
    format: crate::format::OutputFormat,
) -> Result<()> {
    use crate::actions::runtime;

    let (resource_only, block) = split_block_address(resource_ref, block_id)?;
    let id = temper_workflow::operations::parse_ref(resource_only)?;
    let block_id: uuid::Uuid = match block {
        Some(b) => uuid::Uuid::parse_str(b).map_err(|_| {
            TemperError::BadRequest(format!("block half is not a UUID: {b:?}"))
        })?,
        None => {
            return Err(TemperError::BadRequest(
                "a block address needs a block: pass <resource>#<block-uuid> or the block id separately"
                    .into(),
            ))
        }
    };

    let read = runtime::with_client(|client| {
        Box::pin(async move {
            client
                .resources()
                .read_block(uuid::Uuid::from(id), block_id)
                .await
                .map_err(crate::actions::runtime::client_err_to_temper)
        })
    })?;

    match read {
        temper_core::types::provenance::BlockRead::Absent { block_id } => Err(
            TemperError::NotFound(format!("block {block_id} not found or not visible")),
        ),
        read => {
            let rendered = crate::format::render(&read, format)?;
            crate::output::plain(rendered);
            Ok(())
        }
    }
}

/// Split a block address into its resource half and block half. The composed form
/// `<resource>#<block-uuid>` is the one declared string form (span-address-form spec §5):
/// `splitn(2, '#')` — neither the bare-uuid nor the decorated slug-uuid resource form
/// contains `#`, so any further `#` lands in the block half and fails its uuid validation,
/// an input error, never a guess. Input machinery at the CLI trust boundary: the wire never
/// parses this string (HTTP and MCP carry the pair structurally); clause 3's edge properties
/// declare their own parse. The composed form is length-capped; the hashless two-argument
/// form passes through exactly as before this form existed.
fn split_block_address<'a>(
    resource_ref: &'a str,
    block_id: Option<&'a str>,
) -> Result<(&'a str, Option<&'a str>)> {
    const MAX_ADDRESS_LEN: usize = 256;
    if resource_ref.contains('#') {
        if resource_ref.len() > MAX_ADDRESS_LEN {
            return Err(TemperError::BadRequest(format!(
                "composed block address exceeds {MAX_ADDRESS_LEN} bytes"
            )));
        }
        if block_id.is_some() {
            return Err(TemperError::BadRequest(
                "give the composed address <resource>#<block-uuid> or the separate arguments, not both"
                    .into(),
            ));
        }
        let mut halves = resource_ref.splitn(2, '#');
        let resource = halves.next().unwrap_or("");
        let block = halves.next().unwrap_or("");
        if resource.is_empty() || block.is_empty() {
            return Err(TemperError::BadRequest(format!(
                "a composed block address needs both halves: <resource>#<block-uuid>, got {resource_ref:?}"
            )));
        }
        return Ok((resource, Some(block)));
    }
    if let Some(b) = block_id {
        if b.len() > MAX_ADDRESS_LEN {
            return Err(TemperError::BadRequest(format!(
                "block argument exceeds {MAX_ADDRESS_LEN} bytes"
            )));
        }
    }
    Ok((resource_ref, block_id))
}

fn map_projection_error(err: temper_core::projection::ProjectionError) -> TemperError {
    use temper_core::projection::ProjectionError;
    match err {
        ProjectionError::DottedPath { hint } => TemperError::Project(format!(
            "--fields supports top-level keys only; use jq for nested projection: {hint}"
        )),
        ProjectionError::EmptyField => {
            TemperError::Project("--fields contained an empty field name".into())
        }
    }
}

/// Fetch a resource's graph edges, grouped by direction.
///
/// Cloud-only and context-free: the id was already resolved from the ref by
/// `show`. Returns data — `show` decides how to render it.
fn fetch_edges(id: temper_core::types::ids::ResourceId) -> Result<EdgesReport> {
    use crate::actions::runtime;
    use temper_core::types::blob::BlobRelationEdgeDirection;

    let edges: Vec<temper_workflow::types::graph::GraphEdgeRow> = runtime::with_client(|client| {
        Box::pin(async move {
            client
                .resources()
                .edges(uuid::Uuid::from(id))
                .await
                .map_err(crate::actions::runtime::client_err_to_temper)
        })
    })?;

    let outgoing: Vec<_> = edges
        .iter()
        .filter(|e| e.direction == BlobRelationEdgeDirection::Outgoing)
        .cloned()
        .collect();
    let incoming: Vec<_> = edges
        .iter()
        .filter(|e| e.direction == BlobRelationEdgeDirection::Incoming)
        .cloned()
        .collect();

    Ok(EdgesReport { outgoing, incoming })
}

/// Fetch a resource's bidirectional `derived_from` lineage via the API.
///
/// Hits `GET /api/resources/{id}/lineage` and returns ancestors + descendants,
/// each access-gated. An unreadable/absent resource is a NotFound error.
fn fetch_lineage(
    id: temper_core::types::ids::ResourceId,
) -> Result<temper_core::types::lineage::ResourceLineage> {
    use crate::actions::runtime;

    runtime::with_client(|client| {
        Box::pin(async move {
            client
                .resources()
                .lineage(uuid::Uuid::from(id), None)
                .await
                .map_err(crate::actions::runtime::client_err_to_temper)
        })
    })
}

/// Fetch the itemized per-block provenance for a resource via the API.
///
/// Hits `GET /api/resources/{id}/provenance` and returns the rows in
/// `(block, accretion)` order. An unreadable resource returns an empty list
/// (access-scoped in SQL).
fn fetch_provenance(
    id: temper_core::types::ids::ResourceId,
) -> Result<Vec<temper_core::types::provenance::BlockProvenanceRow>> {
    use crate::actions::runtime;

    runtime::with_client(|client| {
        Box::pin(async move {
            client
                .resources()
                .provenance(uuid::Uuid::from(id))
                .await
                .map_err(crate::actions::runtime::client_err_to_temper)
        })
    })
}

/// Parameters for resource update.
pub struct UpdateParams<'a> {
    pub r#ref: &'a str,
    pub type_to: Option<&'a str>,
    pub context_to: Option<&'a str>,
    // Base schema fields
    pub title: Option<&'a str>,
    pub tags: &'a [String],
    pub aliases: &'a [String],
    pub relates_to: &'a [String],
    pub references: &'a [String],
    pub depends_on: &'a [String],
    pub extends: &'a [String],
    pub preceded_by: &'a [String],
    pub derived_from: &'a [String],
    /// Raw `--open-meta` JSON object string: arbitrary open-tier ("bring-your-own")
    /// keys, merged over the repeatable list flags above by `build_open_meta_for_update`.
    pub open_meta: Option<&'a str>,
    /// Raw `--open-meta-add` JSON object string: the ADD channel's generic door, for
    /// list-valued open-tier keys the eight repeatable flags above do not name. Unioned
    /// with those flags into one patch by `build_open_meta_add_for_update`.
    pub open_meta_add: Option<&'a str>,
    // Task-specific fields
    pub stage: Option<&'a str>,
    pub mode: Option<&'a str>,
    pub effort: Option<&'a str>,
    pub seq: Option<i64>,
    pub branch: Option<&'a str>,
    pub pr: Option<&'a str>,
    /// Goal-set ref (`--goal`): resolved via `parse_ref`, folds any existing
    /// `advances`→goal edge and asserts the new one. Mutually exclusive with `clear_goal`.
    pub goal: Option<&'a str>,
    /// Goal-clear (`--clear-goal`): retract the resource's `advances`→goal edge.
    pub clear_goal: bool,
    // Goal-specific fields
    pub status: Option<&'a str>,
    /// Body source flag: `None` (rely on stdin auto-detection — non-empty piped
    /// stdin updates the body; empty implicit stdin means no body update),
    /// `Some("-")` (explicit stdin; errors if empty), or `Some("@<path>")`
    /// (read from file; errors if empty).
    pub body: Option<String>,
    /// Text to add at the end of the body (`--body-append`): `-` or `@<path>`, as `body` takes.
    /// When set, `body` is not resolved, so an implicit stdin pipe is never read as a rewrite.
    pub body_append: Option<String>,
    /// The key that makes a retried `body_append` safe (`--idempotency-key`).
    pub idempotency_key: Option<uuid::Uuid>,
    /// Provenance source refs (`--sources`) — resolved to `ProvenanceSource::Resource`
    /// (refs) or `ProvenanceSource::Remote` (URLs) and attached to the addressed block.
    /// Requires a body update.
    pub sources: &'a [String],
    /// Which content block the body revise + `sources` target (`--content-block`, a block UUID).
    /// `None` → the resource's sole body block; `Some(id)` addresses that block explicitly.
    /// Requires a body update.
    pub content_block: Option<uuid::Uuid>,
    /// Output format, resolved globally upstream in `main`.
    pub format: crate::format::OutputFormat,
    /// Per-act correlation + authorship for the update act (from `--invocation`/`--confidence`/…).
    pub act: temper_core::types::ActInput,
    /// Expectations (`--expect`/`--expect-absent`, and `--expect-body`); `None` is an
    /// unconditional update.
    pub expect: Option<temper_core::types::precondition::ResourceExpect>,
}

/// `resource update`'s expectation: the meta flags' and `--expect-body`'s together, as the one
/// `expect` the wire carries. `None` when neither was given.
pub fn update_expect(
    meta: Option<temper_core::types::precondition::MetaExpect>,
    body: Option<String>,
) -> Option<temper_core::types::precondition::ResourceExpect> {
    match (meta, body) {
        (None, None) => None,
        (meta, body) => Some(temper_core::types::precondition::ResourceExpect {
            body,
            ..meta.map(Into::into).unwrap_or_default()
        }),
    }
}

/// Build a partial `ManagedMeta` from update CLI flags. Returns `None` if no
/// managed-meta-mutating flags were passed.
///
/// `title` is a managed-meta scalar (it lands as `temper-title` in
/// frontmatter); B4 added it here so the surface-side dispatch can hand a
/// partial `ManagedMeta` to the backend's `apply_updates` translator without
/// dropping bare `--title` updates on the floor.
fn build_partial_managed_meta_from_args(
    params: &UpdateParams<'_>,
) -> Option<temper_workflow::types::ManagedMeta> {
    // Identity (`--title`) travels first-class on the update, not through managed_meta —
    // this builder carries only the Property vocabulary.
    let any_set = params.stage.is_some()
        || params.mode.is_some()
        || params.effort.is_some()
        || params.seq.is_some()
        || params.branch.is_some()
        || params.pr.is_some()
        || params.status.is_some();
    if !any_set {
        return None;
    }
    Some(temper_workflow::types::ManagedMeta {
        stage: params.stage.map(String::from),
        mode: params.mode.map(String::from),
        effort: params.effort.map(String::from),
        seq: params.seq,
        branch: params.branch.map(String::from),
        pr: params.pr.map(String::from),
        status: params.status.map(String::from),
        ..Default::default()
    })
}

/// Typed partial `open_meta` payload built from update CLI list flags.
///
/// The relationship flags serialize through
/// [`temper_core::types::graph::ResourceRelationships`] — the type the open tier is projected
/// into when its edges are read — so each flag writes the key the server reads, and a flag
/// cannot name a key of its own. A hand-written `rename` here once sent `depends-on`,
/// `relates-to`, `preceded-by` and `derived-from`, which nothing that reads the open tier
/// recognizes (`open_meta_flags_write_the_keys_the_open_tier_is_read_by` pins this).
///
/// `tags` and `aliases` are metadata rather than relationships, so they sit beside it. Every
/// field skips when empty, so an all-empty value serializes to `{}` — the `None`-on-empty
/// contract is reconstructed by `build_partial_open_meta_from_args`.
#[derive(Debug, serde::Serialize)]
struct PartialOpenMeta<'a> {
    #[serde(skip_serializing_if = "<[String]>::is_empty")]
    tags: &'a [String],
    #[serde(skip_serializing_if = "<[String]>::is_empty")]
    aliases: &'a [String],
    #[serde(flatten)]
    relationships: temper_core::types::graph::ResourceRelationships,
}

/// Parse an open-tier JSON object flag value (`--open-meta`, `--open-meta-add`).
///
/// The open tier is a key/value map, so the value MUST be a JSON object; a
/// malformed string, or a JSON array/scalar, is a hard error rather than a
/// silent drop (parse-don't-validate / escalate). Returns the object `Value`.
///
/// `flag` names the caller's flag in both messages. The two channels differ in
/// what they DO with the object, never in what shape they accept, so they share
/// one parser rather than two that would drift.
fn parse_open_meta_flag(flag: &str, raw: &str) -> Result<serde_json::Value> {
    let value: serde_json::Value = serde_json::from_str(raw)
        .map_err(|e| TemperError::BadRequest(format!("{flag} must be valid JSON: {e}")))?;
    if !value.is_object() {
        return Err(TemperError::BadRequest(format!(
            "{flag} must be a JSON object (e.g. '{{\"marker\":\"x\"}}')"
        )));
    }
    Ok(value)
}

/// Print the self-describing open_meta convention (recognized keys, shapes, FTS-indexing, and
/// discouraged keys). Mirrors the MCP `describe_open_meta` tool — both render the shared
/// [`temper_core::types::schema::OpenMetaConvention`]. Respects `--format`.
///
/// The server's answer by default: the deployment that validates a write is the authority on its
/// schema, and it can differ from this binary's when the versions do. `local` answers from the
/// schema compiled into this binary — the same function the server calls, so the shape is one.
pub fn describe_open_meta(local: bool, format: crate::format::OutputFormat) -> Result<()> {
    if local {
        return render_local(&temper_workflow::schema::describe_open_meta()?, format);
    }
    crate::actions::runtime::render_read(format, move |client| {
        Box::pin(async move { client.schema().describe_open_meta().await })
    })
}

/// `temper resource doc-types [--local]` — the document types; the server's answer by default
/// (see [`describe_open_meta`]).
pub fn doc_types(local: bool, format: crate::format::OutputFormat) -> Result<()> {
    if local {
        return render_local(&temper_workflow::schema::list_doc_types(), format);
    }
    crate::actions::runtime::render_read(format, move |client| {
        Box::pin(async move { client.schema().list_doc_types().await })
    })
}

/// `temper resource describe-type <name> [--local]` — one document type's schema; the server's
/// answer by default (see [`describe_open_meta`]).
pub fn describe_type(name: &str, local: bool, format: crate::format::OutputFormat) -> Result<()> {
    if local {
        return render_local(&temper_workflow::schema::describe_doc_type(name)?, format);
    }
    let name = name.to_string();
    crate::actions::runtime::render_read(format, move |client| {
        Box::pin(async move { client.schema().describe_doc_type(&name).await })
    })
}

fn render_local<T: serde::Serialize>(value: &T, format: crate::format::OutputFormat) -> Result<()> {
    crate::output::plain(crate::format::render(value, format)?);
    Ok(())
}

/// `temper resource connections <ref> [--limit N] [--after NEXT]` — the resource's edges, one
/// page. The answer's `next` is the `--after` of the page that follows; it is null on the last.
pub fn connections(
    r#ref: &str,
    limit: Option<i32>,
    after: Option<String>,
    format: crate::format::OutputFormat,
) -> Result<()> {
    let id = temper_workflow::operations::parse_ref(r#ref)?.0;
    let query = temper_core::types::query_params::ConnectionsQuery { limit, after };
    crate::actions::runtime::render_read(format, move |client| {
        Box::pin(async move { client.resources().list_connections(id, &query).await })
    })
}

/// `temper resource citation-audits <ref>` — the signed audit verdicts on a finding's citations.
pub fn citation_audits(r#ref: &str, format: crate::format::OutputFormat) -> Result<()> {
    let id = temper_workflow::operations::parse_ref(r#ref)?.0;
    crate::actions::runtime::render_read(format, move |client| {
        Box::pin(async move { client.resources().list_citation_audits(id).await })
    })
}

/// The CLI's one open-tier check: discouraged keys (bare `slug`/`title`, whose canonical home is the
/// managed identity fields) surface as a non-blocking stderr warning, and the write proceeds.
///
/// It is advice, never enforcement. Shape is the server's to refuse (ruling R8: the server is the
/// only enforcing copy of request shaping): `DbBackend`'s `validate_open_meta_shape` refuses a
/// recognized key carrying the wrong shape on create, on update's SET half and on the
/// `open_meta_add` union, and the CLI renders that refusal as it renders any other.
fn warn_discouraged_open_meta_keys(open_meta: &serde_json::Value) {
    for warning in temper_workflow::schema::check_discouraged_open_meta_keys(open_meta) {
        output::warning(&warning.message);
    }
}

/// The update surface's REPLACE channel: the explicit `--open-meta` JSON object.
///
/// The repeatable list flags no longer feed this. They used to, and because the wire's
/// `open_meta` merges at the key level, `--tags docs` on a resource holding six tags wrote
/// a one-element list and destroyed the other five — silently, with a success response,
/// under a flag whose help read *"Add tag"*. They now travel on `open_meta_add`
/// ([`build_open_meta_add_for_update`]), which unions.
///
/// `--open-meta` keeps its exact prior meaning, including `{"tags":[]}` to clear a list —
/// the only way to clear one, and the reason the additive channel is a separate field
/// rather than a global "lists always union" rule that would have taken clearing away.
fn build_open_meta_for_update(params: &UpdateParams<'_>) -> Result<Option<serde_json::Value>> {
    let Some(raw) = params.open_meta else {
        return Ok(None);
    };
    let parsed = parse_open_meta_flag("--open-meta", raw)?;
    // The discouraged-key warning reads the SET half only: a null value is the delete verb, so
    // deleting a bare `slug` must not warn about writing one. The verbs ride the wire intact for
    // the server to fold, and shape is the server's to refuse.
    warn_discouraged_open_meta_keys(&strip_open_meta_nulls(&parsed));
    Ok(Some(parsed))
}

/// The SET half of an open_meta object: the null-valued entries (the delete verbs)
/// removed, the rest in stored order, for the discouraged-key warning to read. A non-object
/// passes through untouched; the server refuses it.
fn strip_open_meta_nulls(parsed: &serde_json::Value) -> serde_json::Value {
    match parsed.as_object() {
        Some(obj) => serde_json::Value::Object(
            obj.iter()
                .filter(|(_, v)| !v.is_null())
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
        ),
        None => parsed.clone(),
    }
}

/// The update surface's ADD channel: the repeatable list flags (`--tags`/`--relates-to`/…)
/// AND the generic `--open-meta-add` door beside them.
///
/// The repeatable flags cover eight keys and no more, so before `--open-meta-add` existed
/// any other list-valued key — `reinforced` is the case that first needed one — was
/// reachable from the CLI only through `--open-meta`, which REPLACES: writing one date
/// destroyed every date already stored, silently, with a success response. MCP's
/// `update_resource` has carried a generic `open_meta_add` throughout
/// (`temper_mcp::tools::resources::UpdateResourceInput::open_meta_add`) and the field exists
/// end to end on the wire, so this closes a door that was missing rather than adding a
/// capability.
///
/// One generic flag rather than a `--reinforced` list flag per convention: a per-key flag
/// solves one key and leaves the next additive convention to have this conversation again.
///
/// Both inputs feed the single `open_meta_add` wire field, so where they name the same key
/// the two sets UNION — the channel's own semantics applied to its own two doors, and the
/// server unions over the stored value on top of that. The discouraged-key warning runs once, on
/// the merged object, so a key named by both warns once rather than twice. Shape is the server's
/// to judge, on the union it resolves.
///
/// Returns `None` when neither door was used, so a frontmatter-only update PATCHes nothing
/// on the open tier.
fn build_open_meta_add_for_update(params: &UpdateParams<'_>) -> Result<Option<serde_json::Value>> {
    let named = build_partial_open_meta_from_args(params);
    let generic = params
        .open_meta_add
        .map(|raw| parse_open_meta_flag("--open-meta-add", raw))
        .transpose()?;
    let Some(merged) = union_open_meta_patches(named, generic) else {
        return Ok(None);
    };
    warn_discouraged_open_meta_keys(&merged);
    Ok(Some(merged))
}

/// Union two open-tier patches bound for the one `open_meta_add` wire field.
///
/// Both arguments are objects (or absent). Where a key is a list on both sides the lists
/// concatenate, skipping values already present — the same collapse the server's
/// `union_list` applies, done here only so the patch that leaves the CLI is already the
/// set the caller asked for. Any other collision takes the `--open-meta-add` value, which
/// is then the server's to judge: a non-list on the add channel is refused with a 400
/// rather than replacing the stored list, and that refusal is deliberately left to the one
/// place that owns the rule.
fn union_open_meta_patches(
    named: Option<serde_json::Value>,
    generic: Option<serde_json::Value>,
) -> Option<serde_json::Value> {
    let (named, generic) = match (named, generic) {
        (None, None) => return None,
        (Some(only), None) | (None, Some(only)) => return Some(only),
        (Some(n), Some(g)) => (n, g),
    };
    let mut out = named.as_object().cloned().unwrap_or_default();
    for (key, incoming) in generic.as_object().cloned().unwrap_or_default() {
        match (out.get_mut(&key), &incoming) {
            (Some(serde_json::Value::Array(existing)), serde_json::Value::Array(add)) => {
                for item in add {
                    if !existing.contains(item) {
                        existing.push(item.clone());
                    }
                }
            }
            _ => {
                out.insert(key, incoming);
            }
        }
    }
    Some(serde_json::Value::Object(out))
}

/// Build a partial `open_meta` JSON object from update CLI list flags. Returns
/// `None` if no open-meta list flags were passed (all vecs empty).
fn build_partial_open_meta_from_args(params: &UpdateParams<'_>) -> Option<serde_json::Value> {
    let partial = PartialOpenMeta {
        tags: params.tags,
        aliases: params.aliases,
        relationships: temper_core::types::graph::ResourceRelationships {
            relates_to: params.relates_to.to_vec(),
            extends: params.extends.to_vec(),
            depends_on: params.depends_on.to_vec(),
            references: params.references.to_vec(),
            // No `--parent` flag: the update surface does not set it.
            parent: None,
            preceded_by: params.preceded_by.to_vec(),
            derived_from: params.derived_from.to_vec(),
        },
    };
    let value = serde_json::to_value(&partial).ok()?;
    if value.as_object().is_some_and(|o| o.is_empty()) {
        None
    } else {
        Some(value)
    }
}

/// One edge a reference flag names: the relation and its resolved target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ReferenceEdge {
    relation: temper_workflow::types::graph::EdgeType,
    target: temper_core::types::ids::ResourceId,
}

/// The edges `resource update`'s reference flags name, one per distinct (relation, target).
///
/// A reference flag used to write only its open-tier key (`relates_to`, …) and exit 0. Nothing
/// projects those keys into the graph, so `graph traverse` and `resource connections` never saw
/// the relation the flag's success claimed. Each flag now asserts its edge as
/// well, and every value must therefore be a resource ref: a value that is not one is refused
/// here, before anything is written, rather than written as a key no edge stands behind. A
/// non-resource value (an external URL, a bare slug) still has a door that says what it does:
/// `--open-meta-add`, which writes the key and asserts nothing.
fn reference_edge_plan(params: &UpdateParams<'_>) -> Result<Vec<ReferenceEdge>> {
    use temper_workflow::types::graph::EdgeType;
    let flags: [(&str, &[String], EdgeType); 6] = [
        ("--relates-to", params.relates_to, EdgeType::RelatesTo),
        ("--references", params.references, EdgeType::References),
        ("--depends-on", params.depends_on, EdgeType::DependsOn),
        ("--extends", params.extends, EdgeType::Extends),
        ("--preceded-by", params.preceded_by, EdgeType::PrecededBy),
        ("--derived-from", params.derived_from, EdgeType::DerivedFrom),
    ];
    let mut plan: Vec<ReferenceEdge> = Vec::new();
    for (flag, values, relation) in flags {
        for value in values {
            let target = temper_workflow::operations::parse_ref(value).map_err(|_| {
                TemperError::BadRequest(format!(
                    "{flag} takes a resource ref (a UUID or the decorated `slug-<uuid>` form), \
                     because it asserts a `{relation}` edge to that resource; `{value}` is not \
                     one. Nothing was written. To record a value that is not a resource without \
                     an edge, use --open-meta-add '{{\"{relation}\":[\"{value}\"]}}'."
                ))
            })?;
            let edge = ReferenceEdge { relation, target };
            if !plan.contains(&edge) {
                plan.push(edge);
            }
        }
    }
    Ok(plan)
}

/// Assert each planned reference edge from `source`, after the update has committed.
///
/// Every failure is fatal to the command's exit status: a reference flag never exits 0 without
/// its edge. The update itself has already landed by then, so the edges that did land, and the
/// one that did not, are named on stderr before the typed error is returned. Re-running the same
/// command is safe: the open-tier key is a union (a repeat adds nothing) and an assert upserts on
/// the active-edge invariant.
fn assert_reference_edges(
    runtime: &tokio::runtime::Runtime,
    client: &temper_client::TemperClient,
    source: temper_core::types::ids::ResourceId,
    plan: &[ReferenceEdge],
    act: &temper_core::types::ActInput,
) -> Result<Vec<AssertedReferenceEdge>> {
    use temper_core::types::relationship_requests::AssertRelationshipRequest;
    let mut asserted: Vec<AssertedReferenceEdge> = Vec::with_capacity(plan.len());
    for edge in plan {
        let (edge_kind, polarity, label) = edge.relation.legacy_mapping();
        let req = AssertRelationshipRequest {
            source,
            target: edge.target,
            target_table: Default::default(),
            edge_kind,
            polarity,
            label: label.to_string(),
            weight: 1.0,
            act: act.clone(),
        };
        match runtime.block_on(client.relationships().assert(&req)) {
            Ok(ack) => asserted.push(AssertedReferenceEdge {
                label,
                target: edge.target,
                edge_handle: ack.edge_handle,
            }),
            Err(e) => {
                let landed: Vec<String> = asserted
                    .iter()
                    .map(|a| format!("{} → {}", a.label, a.target))
                    .collect();
                output::warning(format!(
                    "the update landed, but the `{label}` edge to {} was not asserted. Edges \
                     asserted before it: [{}]. Re-running this command is safe.",
                    edge.target,
                    landed.join(", ")
                ));
                return Err(crate::actions::runtime::client_err_to_temper(e));
            }
        }
    }
    Ok(asserted)
}

/// Resolve the update target: parse the ref to an id and read the current server row. The read
/// is the existence check, so an erased or unreadable resource answers here (and drops its
/// projection) before any write. Neither the resource's doc type nor a `--type-to` target is
/// judged here: the server takes any doc-type name, as a create does.
fn resolve_update_target(
    config: &Config,
    params: &UpdateParams<'_>,
) -> Result<temper_core::types::ids::ResourceId> {
    let id = temper_workflow::operations::parse_ref(params.r#ref)?;
    crate::actions::runtime::with_client(|client| {
        Box::pin(async move {
            client
                .resources()
                .get(uuid::Uuid::from(id), None)
                .await
                .map_err(crate::actions::runtime::client_err_to_temper)
        })
    })
    .map_err(|e| drop_projection_if_erased(&config.vault_root, id, e))?;
    Ok(id)
}

/// Update a resource's frontmatter fields.
///
/// Surface responsibilities:
///
/// 1. Resolve the ref and read the row: the read is the existence check, so an erased or
///    unreadable resource answers here (and drops its projection) before any write.
/// 2. `--body` flag resolution (stdin/file → `Option<String>`).
/// 3. Build the update as every door expresses it and dispatch through
///    `resource_write::update`, which shapes it with `temper_workflow::shaping`. Whether the
///    flags suit the resource's doc type is the server's to judge.
/// 4. Render output: JSON `{"temper-slug": ..., "content_hash": ...}` to
///    stdout — the agent show-edit-cat workflow contract (per CLAUDE.md).
pub fn update(config: &Config, params: &UpdateParams<'_>) -> Result<()> {
    use std::io::IsTerminal;

    use temper_workflow::shaping::{GoalChange, UpdateInput};

    // 1. Resolve the ref to an id, reading the current server row.
    let id = resolve_update_target(config, params)?;

    // 2. --body resolution.
    let stdin_is_tty = std::io::stdin().is_terminal();
    let (flag_name, flag) = match params.body_append.as_deref() {
        Some(append) => ("--body-append", Some(append)),
        None => ("--body", params.body.as_deref()),
    };
    let resolved = crate::actions::body_source::resolve_flag_source(
        flag_name,
        flag,
        stdin_is_tty,
        std::io::stdin(),
        crate::actions::body_source::stdin_has_input_within,
    )?;
    let appends = params.body_append.is_some();
    let (resolved_body, body_append) = if appends {
        (None, resolved)
    } else {
        (resolved, None)
    };

    // 2b. Resolve --sources refs → provenance records. A ref that fails to parse is a hard
    // error (escalate). Sources or a --content-block without a body are the server's to refuse.
    let resolved_sources = resolve_provenance_sources(params.sources)?;

    // 2b'. The reference flags' edge targets, refused before any write when one is not a
    //      resource ref (an edge needs a resource at its far end).
    let edge_plan = reference_edge_plan(params)?;

    // 2c. Goal patch: --goal (set/replace, ref resolved via parse_ref) wins; --clear-goal
    // retracts; neither leaves the goal edge untouched. clap's `conflicts_with` guarantees at
    // most one is set, so the ordering here is defensive, not load-bearing.
    let goal = match (params.goal, params.clear_goal) {
        (Some(r), _) => Some(GoalChange::Set(uuid::Uuid::from(
            temper_workflow::operations::parse_ref(r)?,
        ))),
        (None, true) => Some(GoalChange::Clear),
        (None, false) => None,
    };

    // 3. The update, as every door expresses it. `--context-to` and `--type-to` travel as
    // written: the server resolves the context ref and takes any doc-type name.
    let input = UpdateInput {
        title: params.title.map(String::from),
        managed_meta: build_partial_managed_meta_from_args(params),
        open_meta: build_open_meta_for_update(params)?,
        open_meta_add: build_open_meta_add_for_update(params)?,
        content: resolved_body,
        body_append,
        idempotency_key: params.idempotency_key,
        sources: resolved_sources,
        content_block: params.content_block,
        context_to: params.context_to.map(String::from),
        type_to: params.type_to.map(String::from),
        goal,
        // The CLI's body guard is `--expect-body`, carried in `expect`; it sends no header.
        expect: params.expect.clone(),
        act: params.act.clone(),
    };

    // 4. Acquire the client and dispatch the update.
    let (runtime, client) = crate::actions::resource_write::connect()?;
    let updated_row = runtime.block_on(crate::actions::resource_write::update(
        &client,
        uuid::Uuid::from(id),
        input,
    ))?;
    // A write of the body always answers its token. A server that predates `body_append` ignores
    // the field and answers 200, which would otherwise read as an append that landed.
    if appends && updated_row.body_token.is_none() {
        return Err(TemperError::Api(
            "the server did not append: it answered without a body token, so it predates \
             --body-append. Any other field sent with it was applied, but no reference edge was added."
                .to_string(),
        ));
    }

    // 6. Projection refresh: rewrite the affected projection file from
    //    the returned server row. Best-effort — a projection write
    //    failure must not fail the update.
    if let Err(e) = runtime.block_on(async {
        let me = crate::projection::self_owner_ref(&client).await;
        crate::projection::write_resource_file(
            &client,
            &config.vault_root,
            &updated_row,
            me.as_deref(),
        )
        .await
    }) {
        output::warning(format!("could not rewrite projection file: {e}"));
    }

    // 6b. The reference flags' edges. The open-tier key the update just wrote is a soft
    //     declaration that nothing projects into the graph, so the edge is asserted here.
    let edges_asserted = assert_reference_edges(&runtime, &client, id, &edge_plan, &params.act)?;

    // 7. Emit the flat UpdateActionResult to stdout (Task 9: replaces the
    //    bespoke { "temper-slug", "content_hash" } shape).
    let result = UpdateActionResult {
        status: "ok",
        resource: updated_row,
        edges_asserted,
    };
    let rendered = render_action_result_with_ref(&result, params.format)?;
    crate::output::plain(rendered);

    Ok(())
}

/// `temper resource meta get <ref>` — the frontmatter-only read (`GET /api/resources/{id}/meta`).
/// The body is untouched; both meta tiers answer filled. 404 when absent or unreadable.
pub fn meta_get(r#ref: &str, fmt: crate::format::OutputFormat) -> Result<()> {
    let id = temper_workflow::operations::parse_ref(r#ref)?;
    let view = crate::actions::runtime::with_client(|client| {
        Box::pin(async move {
            client
                .resources()
                .get_meta(uuid::Uuid::from(id))
                .await
                .map_err(crate::actions::runtime::client_err_to_temper)
        })
    })?;
    let rendered = crate::format::render(&view, fmt)?;
    output::plain(rendered);
    Ok(())
}

/// Args for [`meta_set`] — the metadata-only full-replace write.
pub struct MetaSetParams<'a> {
    pub r#ref: &'a str,
    /// `--managed`; `None` (the flag omitted) leaves the managed tier untouched, as `'{}'` does.
    pub managed: Option<&'a str>,
    pub open: &'a str,
    /// Meta expectations (`--expect`/`--expect-absent`); `None` is an unconditional write.
    pub expect: Option<temper_core::types::precondition::MetaExpect>,
    pub act: temper_core::types::ActInput,
    pub format: crate::format::OutputFormat,
}

/// `temper resource meta set <ref> [--managed '<json>'] --open '<json>'` — the metadata-only PUT.
/// The backend MERGES per key in both tiers (named keys overwrite, omitted keys preserved —
/// observed at the wire, not inherited from the route comment). No body revise, no re-chunk.
/// Mirrors the MCP `update_resource_meta` sibling.
pub fn meta_set(params: MetaSetParams<'_>) -> Result<()> {
    let id = temper_workflow::operations::parse_ref(params.r#ref)?;
    let payload = meta_set_payload(id, params.managed, params.open, params.expect, params.act)?;

    let view = crate::actions::runtime::with_client(|client| {
        Box::pin(async move {
            client
                .resources()
                .update_meta(uuid::Uuid::from(id), &payload)
                .await
                .map_err(crate::actions::runtime::client_err_to_temper)
        })
    })?;
    let rendered = crate::format::render(&view, params.format)?;
    output::plain(rendered);
    Ok(())
}

/// The wire request `resource meta set` sends: [`meta_set`]'s whole translation from flags to
/// `PUT /api/resources/{id}/meta`, kept apart so a test can compare two spellings' requests.
///
/// An omitted `--managed` is the empty managed tier, not a missing one: the wire field is
/// required, and the backend writes only the managed keys a request names, so an empty tier
/// writes none and every stored managed key is preserved. The payload's resource_id/hash fields
/// are vestigial wire baggage carried as named placeholders, not claims: the handler takes the
/// id from the path and the backend recomputes hashes.
fn meta_set_payload(
    id: temper_core::types::ResourceId,
    managed: Option<&str>,
    open: &str,
    expect: Option<temper_core::types::precondition::MetaExpect>,
    act: temper_core::types::ActInput,
) -> Result<temper_core::types::managed_meta::MetaUpdatePayload> {
    let managed_meta: temper_workflow::types::ManagedMeta = match managed {
        Some(raw) => serde_json::from_str(raw).map_err(|e| {
            TemperError::Api(format!(
                "--managed is not a valid managed-meta object (the closed temper-* vocabulary; \
                 an unknown key is refused): {e}"
            ))
        })?,
        None => Default::default(),
    };
    let open_meta: serde_json::Value = serde_json::from_str(open)
        .map_err(|e| TemperError::Api(format!("--open is not valid JSON: {e}")))?;
    if !open_meta.is_object() {
        return Err(TemperError::Api("--open must be a JSON object".to_string()));
    }
    Ok(temper_core::types::managed_meta::MetaUpdatePayload {
        expect,
        resource_id: id,
        managed_meta,
        open_meta,
        managed_hash: String::new(),
        open_hash: String::new(),
        act,
    })
}

/// Args for [`audit_citation`] — the block-addressed citation-audit write.
pub struct AuditCitationParams<'a> {
    pub block: uuid::Uuid,
    pub source: &'a str,
    pub value: f64,
    pub reason: Option<&'a str>,
    pub act: temper_core::types::ActInput,
    pub format: crate::format::OutputFormat,
}

/// `temper resource audit-citation <block> --source <ref> --value <-1..1>` — the
/// block-addressed citation-audit door (`POST /api/citation-audits`). The finding that
/// owns the block is resolved server-side; the caller never names one.
///
/// Deliberately NOT `resolve_provenance_source` (the one-classifier convention): that
/// classifier maps URLs to the `Remote` kind, and the audit door refuses every
/// non-Resource kind — mapping a URL just to eat the door's 400 would trade a clear
/// client-side sentence for a server round-trip. `--source` is therefore a resource ref
/// only, and the help says so.
pub fn audit_citation(params: AuditCitationParams<'_>) -> Result<()> {
    use temper_core::types::citation_audit::BlockCitationAuditRequest;
    use temper_core::types::provenance::ProvenanceSource;

    if !(-1.0..=1.0).contains(&params.value) {
        return Err(TemperError::Api(format!(
            "--value {} is outside [-1.0, 1.0] — the signed defensibility verdict, never a \
             claim about what the source says",
            params.value
        )));
    }
    let source_id = temper_workflow::operations::parse_ref(params.source)?;

    let req = BlockCitationAuditRequest {
        block_id: params.block,
        source: ProvenanceSource::Resource(uuid::Uuid::from(source_id)),
        value: params.value,
        reason: params.reason.map(|s| s.to_string()),
        act: params.act,
    };

    let audit_id = crate::actions::runtime::with_client(|client| {
        Box::pin(async move {
            client
                .resources()
                .record_citation_audit_for_block(&req)
                .await
                .map_err(crate::actions::runtime::client_err_to_temper)
        })
    })?;
    let rendered = crate::format::render(&audit_id, params.format)?;
    output::plain(rendered);
    Ok(())
}

/// Args for [`annotate`] — the annotate-only provenance backfill (issue #355).
pub struct AnnotateParams<'a> {
    /// Resource ref: a UUID or the decorated `slug-<uuid>` form.
    pub r#ref: &'a str,
    /// Provenance source refs/URLs (`--sources`) — resolved to `ProvenanceSource::Resource` (refs) or
    /// `ProvenanceSource::Remote` (URLs, locator fragment preserved). Non-empty (clap `required`).
    pub sources: &'a [String],
    /// Which content block to annotate (`--content-block`, a block UUID). `None` → the sole body block.
    pub content_block: Option<uuid::Uuid>,
    /// Output format, resolved globally upstream in `main`.
    pub format: crate::format::OutputFormat,
    /// Per-act correlation + authorship for the annotate act.
    pub act: temper_core::types::ActInput,
}

/// Attach provenance sources to a resource's block WITHOUT a body revise (issue #355).
///
/// The annotate-only counterpart to `update --sources`: it records block-provenance rows on the
/// addressed block with no re-chunk/re-embed (body_hash + embeddings unchanged). Verify the recorded
/// rows with `resource show --provenance`.
pub fn annotate(config: &Config, params: AnnotateParams<'_>) -> Result<()> {
    // Resolve the ref to an id and read the row first: the read is the existence check, so an
    // erased or unreadable resource answers here (and drops its projection) before any write.
    let id = temper_workflow::operations::parse_ref(params.r#ref)?;
    crate::actions::runtime::with_client(|client| {
        Box::pin(async move {
            client
                .resources()
                .get(uuid::Uuid::from(id), None)
                .await
                .map_err(crate::actions::runtime::client_err_to_temper)
        })
    })
    .map_err(|e| drop_projection_if_erased(&config.vault_root, id, e))?;

    // Resolve --sources refs → provenance records. A ref that fails to parse is a hard error
    // (escalate, never a silent drop). clap guarantees the list is non-empty (`required = true`).
    let resolved_sources = resolve_provenance_sources(params.sources)?;

    let input = temper_workflow::shaping::AnnotateInput {
        sources: resolved_sources,
        content_block: params.content_block,
        act: params.act.clone(),
    };

    let (runtime, client) = crate::actions::resource_write::connect()?;
    let annotated = runtime.block_on(crate::actions::resource_write::annotate(
        &client,
        uuid::Uuid::from(id),
        input,
    ))?;

    // The resource body is unchanged, so there is no projection file to rewrite — emit the same flat
    // action result `update` does (status + resource row), so the two write verbs read identically.
    // Transitional narrowing — see the note in `create`.
    let result = UpdateActionResult {
        status: "ok",
        resource: annotated,
        edges_asserted: Vec::new(),
    };
    let rendered = render_action_result_with_ref(&result, params.format)?;
    crate::output::plain(rendered);
    Ok(())
}

#[cfg(test)]
mod list_helpers_tests {
    use super::*;
    use temper_workflow::types::resource::{ResourceSortField, SortOrder};

    /// Every value the goal schema declares is accepted by the `--status` filter.
    ///
    /// Enumerated rather than spot-checked: the filter and the write path must accept the
    /// same set, and a value writable but not filterable would be a status you can set and
    /// then never find.
    #[test]
    fn status_filter_accepts_every_schema_status() {
        for status in ["active", "completed", "paused", "cancelled"] {
            assert!(
                validate_status_filter(status).is_ok(),
                "--status {status} is declared by goal.schema.json and must be accepted"
            );
        }
    }

    /// The guard for the original defect: `--status bogus-value` returned all 43 goals.
    ///
    /// Paired deliberately with the accept-test above. A filter test alone cannot see
    /// "accepts everything" — that was green for every valid value while the bug was live.
    #[test]
    fn status_filter_rejects_a_value_outside_the_enum() {
        let err = validate_status_filter("bogus-value")
            .expect_err("a status outside the goal enum must be rejected, not scanned");
        let msg = err.to_string();
        assert!(
            msg.contains("bogus-value"),
            "the error must name the offending value so the caller can fix it; got: {msg}"
        );
    }

    /// A type-scoped filter on the wrong doc type errors instead of claiming to be ignored.
    ///
    /// All three of `--stage`/`--goal`/`--status` are sent to the server unconditionally,
    /// so the previous hint — "ignored for {type}" — was false, and false in the expensive
    /// direction: `--type goal --stage backlog` printed it above `total: 0` while 48 goals
    /// existed, inviting the reader to conclude no goals matched.
    #[test]
    fn mismatched_filter_error_names_the_flag_and_both_types() {
        let err = mismatched_filter_err("--stage", "task", "goal");
        let msg = err.to_string();
        assert!(msg.contains("--stage"), "must name the flag; got: {msg}");
        assert!(
            msg.contains("task") && msg.contains("goal"),
            "must name both the type it applies to and the type given; got: {msg}"
        );
        assert!(
            !msg.contains("ignored"),
            "must not repeat the word that made the old hint false; got: {msg}"
        );
    }

    /// No `--tag` is no filter — `None`, never `Some("")`. An empty CSV would reach the
    /// server as a filter that matches everything, which is the same "flag present, nothing
    /// filtered" shape this filter's goal exists to eliminate.
    #[test]
    fn no_tag_flag_sends_no_tag_filter() {
        assert_eq!(resolve_tag_csv(&[]).unwrap(), None);
    }

    /// Repeated `--tag` joins to the CSV the GET carries. Order is preserved here; the server
    /// sorts and dedupes, so this only has to be lossless.
    #[test]
    fn repeated_tags_join_to_csv() {
        let tags = vec!["ci".to_string(), "security".to_string()];
        assert_eq!(
            resolve_tag_csv(&tags).unwrap().as_deref(),
            Some("ci,security")
        );
    }

    /// A tag containing a comma is REFUSED, not split. Over the wire `--tag "a,b"` would
    /// arrive as two tags and — because multiple tags AND — return a strictly narrower set
    /// than the caller asked for, silently. Escalate instead of quietly answering a
    /// different question.
    #[test]
    fn a_tag_containing_a_comma_is_refused_not_split() {
        let tags = vec!["a,b".to_string()];
        let err = resolve_tag_csv(&tags)
            .expect_err("a comma in a tag must be refused — the transport would split it");
        let msg = err.to_string();
        assert!(
            msg.contains("comma"),
            "the refusal must name the comma so the caller can fix it; got: {msg}"
        );
    }

    /// An empty or whitespace-only `--tag` matches nothing and is almost certainly a shell
    /// accident (`--tag "$UNSET"`). Refuse rather than return a confident empty page.
    #[test]
    fn an_empty_tag_is_refused() {
        assert!(resolve_tag_csv(&["".to_string()]).is_err());
        assert!(resolve_tag_csv(&["   ".to_string()]).is_err());
    }

    /// A `ListParams` with every field defaulted to "absent", for tests that vary one axis.
    /// Borrows the slices the caller owns, because `ListParams` holds references.
    fn list_params<'a>(tag: &'a [String], cogmap: &'a [String]) -> ListParams<'a> {
        ListParams {
            doc_type: None,
            tag,
            context: None,
            cogmap,
            ids: &[],
            limit: None,
            all: false,
            offset: None,
            page: None,
            sort: None,
            title_contains: None,
            stage: None,
            goal: None,
            status: None,
            format: crate::format::OutputFormat::Json,
            with: &[],
            without: &[],
            fields: &[],
        }
    }

    /// The empty set — a default `list`.
    fn no_sections() -> SectionSet {
        SectionSet::default()
    }

    /// What `--with open-meta` resolves to.
    fn open_meta_section() -> SectionSet {
        [ResourceSection::OpenMeta].into_iter().collect()
    }

    /// Every `--flag` on `ListParams` lands in the wire field it names.
    ///
    /// This is the guard the CLI list path never had. `list` returns `Result<()>` and prints
    /// its rows, so no test downstream of `list_api_params` can observe an assignment: the one
    /// e2e that drives `commands::resource::list` passed every filter as absent, which means
    /// deleting `tags: resolve_tag_csv(...)` — or `stage`, `goal`, `q`, `sort`, `limit`,
    /// `offset` — kept the whole suite green. The tag filter's own e2e tests do not close this:
    /// they call `client.resources().list(&ResourceListParams { tags: ... })` directly, one
    /// call BELOW the seam, so they prove the CSV filters and prove nothing about how it got
    /// there.
    ///
    /// Asserting field-by-field rather than against a whole struct is deliberate: a single
    /// `assert_eq!` on `ResourceListParams` would fail as one opaque diff, and would need
    /// rewriting every time an unrelated field is added.
    #[test]
    fn every_list_flag_reaches_its_api_field() {
        use temper_workflow::types::resource::{ResourceSortField, SortOrder};

        let tags = vec!["ci".to_string(), "security".to_string()];
        let goal_uuid = uuid::Uuid::now_v7();
        let goal_ref = format!("some-goal-{goal_uuid}");

        let mut params = list_params(&tags, &[]);
        params.doc_type = Some("task");
        params.context = Some("@me/temper");
        params.stage = Some("in-progress");
        params.goal = Some(goal_ref.as_str());
        params.title_contains = Some("filter");
        params.sort = Some("created:asc");
        params.limit = Some(7);
        params.offset = Some(3);

        let api =
            list_api_params(&params, &no_sections()).expect("a well-formed ListParams must build");

        assert_eq!(api.doc_type_name.as_deref(), Some("task"), "--type");
        assert_eq!(api.tags.as_deref(), Some("ci,security"), "--tag");
        assert_eq!(api.context_ref.as_deref(), Some("@me/temper"), "--context");
        assert_eq!(api.stage.as_deref(), Some("in-progress"), "--stage");
        assert_eq!(api.goal, Some(goal_uuid), "--goal (resolved from the ref)");
        assert_eq!(api.q.as_deref(), Some("filter"), "--title-contains -> q");
        assert_eq!(api.limit, Some(7), "--limit");
        assert_eq!(api.offset, Some(3), "--offset");
        // The sort enums derive no `PartialEq`, so these match rather than compare. Both are
        // closed unit-variant sets, so a `matches!` here is exhaustive over what can be sent.
        assert!(
            matches!(api.sort, Some(ResourceSortField::Created)),
            "--sort field must reach `sort`; got {:?}",
            api.sort
        );
        assert!(
            matches!(api.order, Some(SortOrder::Asc)),
            "--sort direction must reach `order`; got {:?}",
            api.order
        );
    }

    /// `--status` and `--cogmap` cannot ride the fixture above — `--status` applies only to
    /// `--type goal`, and `--cogmap` is mutually exclusive with `--context`. They reach their
    /// fields on the same terms, and are asserted here so the seam covers all of them.
    #[test]
    fn status_and_cogmap_reach_their_api_fields() {
        let cogmap_uuid = uuid::Uuid::now_v7();
        let cogmaps = vec![format!("some-map-{cogmap_uuid}")];

        let mut goal_params = list_params(&[], &[]);
        goal_params.doc_type = Some("goal");
        goal_params.status = Some("active");
        let api = list_api_params(&goal_params, &no_sections())
            .expect("a goal-scoped --status must build");
        assert_eq!(api.status.as_deref(), Some("active"), "--status");

        let cogmap_params = list_params(&[], &cogmaps);
        let api = list_api_params(&cogmap_params, &no_sections())
            .expect("a --cogmap with no --context must build");
        assert_eq!(
            api.cogmap_ids.as_deref(),
            Some(cogmap_uuid.to_string().as_str()),
            "--cogmap (resolved from the ref)"
        );
    }

    /// `--ids` resolves each ref to its trailing UUID and joins them in order, refusing a
    /// malformed ref and a set over the id-set bound before any round-trip.
    #[test]
    fn ids_csv_resolves_decorated_and_bare_refs() {
        assert_eq!(resolve_ids_csv(&[]).unwrap(), None);
        let (u1, u2) = (uuid::Uuid::now_v7(), uuid::Uuid::now_v7());
        let refs = vec![format!("some-note-{u1}"), u2.to_string()];
        assert_eq!(
            resolve_ids_csv(&refs).unwrap().as_deref(),
            Some(format!("{u1},{u2}").as_str())
        );
        assert!(resolve_ids_csv(&["junk".to_string()]).is_err());
        let over = vec![uuid::Uuid::nil().to_string(); MAX_ID_SET_IDS + 1];
        assert!(resolve_ids_csv(&over).is_err());
        let at = vec![uuid::Uuid::nil().to_string(); MAX_ID_SET_IDS];
        assert!(resolve_ids_csv(&at).is_ok());
    }

    /// `--ids` reaches `ids`, and lifts the page size to at least the number of ids, so a
    /// by-id read is never truncated by the default page. A larger explicit `--limit` is kept,
    /// and `--all` stays uncapped.
    #[test]
    fn ids_reach_their_field_and_raise_the_page_limit() {
        let refs: Vec<String> = (0..25).map(|_| uuid::Uuid::now_v7().to_string()).collect();
        let mut params = list_params(&[], &[]);
        params.ids = &refs;
        let api = list_api_params(&params, &no_sections()).expect("--ids must build");
        assert_eq!(api.ids.as_deref(), Some(refs.join(",").as_str()), "--ids");
        assert_eq!(api.limit, Some(25), "default page raised to the id count");

        params.limit = Some(100);
        let api = list_api_params(&params, &no_sections()).unwrap();
        assert_eq!(api.limit, Some(100), "a larger --limit is kept");

        params.limit = Some(5);
        let api = list_api_params(&params, &no_sections()).unwrap();
        assert_eq!(api.limit, Some(25), "a smaller --limit is raised");

        params.limit = None;
        params.all = true;
        let api = list_api_params(&params, &no_sections()).unwrap();
        assert_eq!(api.limit, None, "--all stays uncapped");
    }

    /// `--page` counts in the page size actually sent: with `--ids` raising it to the id count,
    /// page 2 starts after the raised page, never inside it.
    #[test]
    fn ids_pages_count_in_the_raised_limit() {
        let refs: Vec<String> = (0..25).map(|_| uuid::Uuid::now_v7().to_string()).collect();
        let mut params = list_params(&[], &[]);
        params.ids = &refs;
        params.page = Some(2);
        let api = list_api_params(&params, &no_sections()).unwrap();
        assert_eq!(api.limit, Some(25));
        assert_eq!(api.offset, Some(25), "page 2 begins after the 25-row page");
    }

    /// Asking for a section changes the `sections` param and **nothing else** — the page
    /// size included.
    ///
    /// This is what makes one builder safe to share. `list` and `list --meta-only` carried
    /// character-identical copies of the param build until they were collapsed; the risk of
    /// collapsing them is that a difference gets flattened away, so the one surviving
    /// difference is pinned. `sections` must stay `None` on the default path rather than
    /// `Some("")` — the field is `skip_serializing_if = "Option::is_none"`, so the two are
    /// different wires, which is why `SectionSet::to_csv` answers `None` for the empty set.
    ///
    /// **`limit` is now inside the equality**, not excluded from it. It used to be the
    /// second permitted difference (`DEFAULT_META_LIST_LIMIT = 50`); with one default,
    /// asking for a section that no longer changes the row type must not change how many
    /// rows come back either.
    #[test]
    fn asking_for_a_section_changes_only_the_sections_param() {
        let params = list_params(&[], &[]);

        let full = list_api_params(&params, &no_sections()).expect("full list builds");
        let meta = list_api_params(&params, &open_meta_section()).expect("meta list builds");

        assert_eq!(full.limit, Some(DEFAULT_LIST_LIMIT as i64));
        assert_eq!(
            meta.limit, full.limit,
            "one default: a section request must not resize the page"
        );
        assert_eq!(full.sections, None, "the default path asks for no sections");
        assert_eq!(
            meta.sections.as_deref(),
            Some("open-meta"),
            "the section path asks for a PART of the one shape, not a second response type"
        );

        // Every OTHER field agrees, so the shared builder is not flattening a second
        // difference. Compared through serde because `ResourceListParams` derives no
        // `PartialEq` — and comparing the wire form is the stronger check anyway, since the
        // wire is what the two paths actually differ on.
        let mut full_wire = serde_json::to_value(&full).expect("serialize full params");
        let mut meta_wire = serde_json::to_value(&meta).expect("serialize meta params");
        for wire in [&mut full_wire, &mut meta_wire] {
            let obj = wire.as_object_mut().expect("params serialize to an object");
            obj.remove("sections");
        }
        assert_eq!(
            full_wire, meta_wire,
            "the two paths must differ ONLY in sections"
        );
    }

    /// `--all` overrides the default page cap on both paths — it is the one flag whose effect
    /// is an ABSENT wire value, so an assignment test cannot see it and it needs its own case.
    #[test]
    fn all_removes_the_page_cap_on_both_paths() {
        let mut params = list_params(&[], &[]);
        params.all = true;

        assert_eq!(
            list_api_params(&params, &no_sections())
                .expect("builds")
                .limit,
            None
        );
        assert_eq!(
            list_api_params(&params, &open_meta_section())
                .expect("builds")
                .limit,
            None
        );
    }

    /// `--stage` on a mismatched `--type` still errors, but omitting `--type` is NOT a
    /// mismatch. This is the guard that changed when `--type` became optional: with no type
    /// named there is no conflicting claim to refuse, and `--stage backlog` alone honestly
    /// narrows to backlog tasks (only tasks carry a stage).
    #[test]
    fn a_type_scoped_filter_errors_only_when_a_type_was_named() {
        // Named and mismatched -> still an error. This is the behavior `--type`'s becoming
        // optional must not have weakened.
        assert!(check_type_scoped_filters(Some("goal"), Some("backlog"), None).is_err());
        assert!(check_type_scoped_filters(Some("task"), None, Some("active")).is_err());

        // Named and matching -> no refusal.
        assert!(check_type_scoped_filters(Some("task"), Some("backlog"), None).is_ok());
        assert!(check_type_scoped_filters(Some("goal"), None, Some("active")).is_ok());

        // Type OMITTED -> no refusal for any of them. There is no stated type to conflict with.
        assert!(check_type_scoped_filters(None, Some("backlog"), None).is_ok());
        assert!(check_type_scoped_filters(None, None, Some("active")).is_ok());
    }

    /// `--goal` is not task-scoped: the server matches any resource holding a live
    /// `advances`→goal edge, and a goal's `decision` and `evidence` records carry one. So
    /// `--type evidence --goal <ref>` passes the type guard and sends both filters.
    #[test]
    fn goal_filter_pairs_with_any_named_type() {
        let goal_uuid = uuid::Uuid::now_v7();
        let goal_ref = format!("some-goal-{goal_uuid}");
        for doc_type in ["task", "evidence", "decision"] {
            let mut params = list_params(&[], &[]);
            params.doc_type = Some(doc_type);
            params.goal = Some(goal_ref.as_str());
            assert!(
                check_type_scoped_filters(params.doc_type, params.stage, params.status).is_ok(),
                "--type {doc_type} --goal must not be refused"
            );
            let api = list_api_params(&params, &no_sections()).unwrap();
            assert_eq!(api.doc_type_name.as_deref(), Some(doc_type));
            assert_eq!(api.goal, Some(goal_uuid));
        }
    }

    #[test]
    fn parse_sort_field_aliases() {
        assert!(matches!(
            parse_sort_arg("updated").unwrap().0,
            ResourceSortField::Updated
        ));
        assert!(matches!(
            parse_sort_arg("created_at").unwrap().0,
            ResourceSortField::Created
        ));
        assert!(matches!(
            parse_sort_arg("context").unwrap().0,
            ResourceSortField::ContextName
        ));
        assert!(matches!(
            parse_sort_arg("doc-type").unwrap().0,
            ResourceSortField::DocTypeName
        ));
    }

    #[test]
    fn parse_sort_direction_defaults_per_field() {
        // Time/seq fields default to descending (newest/highest first).
        assert!(matches!(
            parse_sort_arg("updated").unwrap().1,
            SortOrder::Desc
        ));
        assert!(matches!(parse_sort_arg("seq").unwrap().1, SortOrder::Desc));
        // Textual fields default to ascending (A→Z).
        assert!(matches!(parse_sort_arg("title").unwrap().1, SortOrder::Asc));
        assert!(matches!(parse_sort_arg("stage").unwrap().1, SortOrder::Asc));
    }

    #[test]
    fn parse_sort_explicit_direction_overrides_default() {
        let (f, o) = parse_sort_arg("title:desc").unwrap();
        assert!(matches!(f, ResourceSortField::Title));
        assert!(matches!(o, SortOrder::Desc));
        let (_, o) = parse_sort_arg("updated:asc").unwrap();
        assert!(matches!(o, SortOrder::Asc));
    }

    #[test]
    fn parse_sort_rejects_unknown_field_and_direction() {
        // A bad field or direction is a hard error, never a silent mis-sort.
        assert!(parse_sort_arg("bogus").is_err());
        assert!(parse_sort_arg("title:sideways").is_err());
    }

    #[test]
    fn resolve_list_limit_all_means_no_cap() {
        assert_eq!(resolve_list_limit(true, None), None);
        // `--all` wins over any (clap-excluded) limit.
        assert_eq!(resolve_list_limit(true, Some(5)), None);
    }

    /// An explicit `--limit` is honoured unchanged — the default applies only when the
    /// caller asked for nothing, and no clamp exists on either side.
    #[test]
    fn resolve_list_limit_uses_explicit_then_the_one_default() {
        assert_eq!(resolve_list_limit(false, Some(5)), Some(5));
        assert_eq!(resolve_list_limit(false, Some(10_000)), Some(10_000));
        assert_eq!(
            resolve_list_limit(false, None),
            Some(DEFAULT_LIST_LIMIT as i64)
        );
    }

    /// `--page 1` is the first page, which is offset 0 — not offset 20.
    #[test]
    fn page_one_is_offset_zero() {
        assert_eq!(resolve_list_offset(Some(1), None, None), 0);
        assert_eq!(resolve_list_offset(Some(1), None, Some(5)), 0);
    }

    /// **`--page` counts in the effective page size, not in a hardcoded default.**
    ///
    /// `--page 3 --limit 5` starts at row 10. Resolving against a hardcoded 20 would give
    /// 40 — a page that skips 30 rows and looks entirely plausible from the outside, which
    /// is what makes this the failure mode worth a named witness rather than a comment.
    #[test]
    fn page_resolves_against_the_effective_limit() {
        assert_eq!(resolve_list_offset(Some(3), None, Some(5)), 10);
        // And with no `--limit`, the same page number counts in the one default.
        assert_eq!(
            resolve_list_offset(Some(3), None, None),
            2 * DEFAULT_LIST_LIMIT
        );
    }

    /// With no `--page`, `--offset` passes through verbatim; with neither, the walk starts
    /// at the top.
    #[test]
    fn offset_passes_through_when_no_page_is_given() {
        assert_eq!(resolve_list_offset(None, Some(37), Some(5)), 37);
        assert_eq!(resolve_list_offset(None, None, Some(5)), 0);
    }

    /// **`truncated` is read off the wire, never recomputed from the rendered page.**
    ///
    /// The response here is deliberately self-contradictory by the client's OLD rule:
    /// `offset + returned == total`, which `inject_truncation_signal` would have rendered as
    /// `truncated: false`. The server said `true`. The envelope must say what the server
    /// said — the client is not a second opinion about a page it did not build.
    #[test]
    fn truncated_comes_from_the_wire_not_the_client() {
        use temper_workflow::types::resource::{ResourceFacets, ResourceListResponse};

        let response = ResourceListResponse {
            rows: Vec::new(),
            total: 5,
            facets: ResourceFacets::default(),
            returned: 5,
            // `offset + returned == total`: the retired client-side derivation says `false`.
            truncated: true,
            limit: Some(5),
            offset: 0,
        };

        let envelope = build_list_envelope(&response, &[]).expect("envelope builds");

        assert_eq!(
            envelope["truncated"],
            serde_json::json!(true),
            "the wire's verdict survives: {envelope}"
        );
        assert_eq!(
            envelope["returned"],
            serde_json::json!(5),
            "`returned` is the wire field, not `rows.len()` — the page here carries no rows"
        );
        // And the rest of the paging state rides along, which is what a caller pages on.
        assert_eq!(envelope["limit"], serde_json::json!(5));
        assert_eq!(envelope["offset"], serde_json::json!(0));
        assert_eq!(envelope["total"], serde_json::json!(5));
    }
}

#[cfg(test)]
mod build_helpers_tests {
    use super::*;

    /// Construct an `UpdateParams` with all optional/list fields defaulted.
    /// Tests override only the fields they exercise.
    fn empty_update_params(r#ref: &str) -> UpdateParams<'_> {
        UpdateParams {
            expect: None,
            r#ref,
            type_to: None,
            context_to: None,
            title: None,
            tags: &[],
            aliases: &[],
            relates_to: &[],
            references: &[],
            depends_on: &[],
            extends: &[],
            preceded_by: &[],
            derived_from: &[],
            open_meta: None,
            open_meta_add: None,
            stage: None,
            mode: None,
            effort: None,
            seq: None,
            branch: None,
            pr: None,
            goal: None,
            clear_goal: false,
            status: None,
            body: None,
            body_append: None,
            idempotency_key: None,
            sources: &[],
            content_block: None,
            format: crate::format::OutputFormat::Json,
            act: temper_core::types::ActInput::default(),
        }
    }

    #[test]
    fn origin_uri_from_url_source() {
        // A URL `--from` becomes the resource's origin (verbatim — casing preserved for the
        // display URL; the server normalizes only the dedup key).
        assert_eq!(
            origin_uri_from_source(Some("https://Example.com/issue/42"), false),
            Some("https://Example.com/issue/42".to_owned())
        );
        assert_eq!(
            origin_uri_from_source(Some("http://a.test/x"), false),
            Some("http://a.test/x".to_owned())
        );
    }

    #[test]
    fn origin_uri_none_for_local_path_source() {
        // A local `--from` path has no external origin.
        assert_eq!(origin_uri_from_source(Some("./notes/doc.pdf"), false), None);
        assert_eq!(origin_uri_from_source(Some("/abs/path.md"), false), None);
    }

    #[test]
    fn origin_uri_suppressed_by_no_source() {
        // `--no-source` opts out entirely, preserving the pre-#352 empty-origin behavior.
        assert_eq!(
            origin_uri_from_source(Some("https://example.com/x"), true),
            None
        );
    }

    #[test]
    fn origin_uri_none_when_no_from() {
        assert_eq!(origin_uri_from_source(None, false), None);
    }

    // Identity (`--title`) is a first-class wire field since Phase 2 — it travels
    // on `UpdateInput.title`, not through `build_partial_managed_meta_from_args`
    // (which now carries only the Property vocabulary). The former "title propagates
    // through the partial managed_meta" guards were removed with that reshape.

    // --- issue #307: --open-meta arbitrary open-tier keys (create + update) ---

    #[test]
    fn parse_open_meta_flag_accepts_object() {
        let v = parse_open_meta_flag("--open-meta", r#"{"marker":"x","n":1}"#).expect("object");
        assert_eq!(v.get("marker"), Some(&serde_json::json!("x")));
        assert_eq!(v.get("n"), Some(&serde_json::json!(1)));
    }

    /// The CLI does not judge open-tier shape on update: a mis-shaped recognized key rides the
    /// wire as typed, for the server's `validate_open_meta_shape` to refuse (ruling R8). The
    /// refusal itself is witnessed through the binary in the e2e suite
    /// (`open_meta_shape_refusal_doors_test`).
    #[test]
    fn a_misshaped_recognized_key_rides_the_update_wire_unjudged() {
        let mut params = empty_update_params("foo");
        params.open_meta = Some(r#"{"descriptor": 42}"#);
        assert_eq!(
            build_open_meta_for_update(&params).expect("the CLI does not refuse shape"),
            Some(serde_json::json!({"descriptor": 42}))
        );
    }

    #[test]
    fn parse_open_meta_flag_rejects_non_object_and_malformed() {
        // A JSON array/scalar is not a key/value map → hard error.
        assert!(parse_open_meta_flag("--open-meta", r#"["a","b"]"#).is_err());
        assert!(parse_open_meta_flag("--open-meta", "42").is_err());
        // Malformed JSON → hard error (never a silent drop).
        assert!(parse_open_meta_flag("--open-meta", "{not json").is_err());
    }

    #[test]
    fn a_null_valued_key_rides_the_update_wire_as_a_delete_verb() {
        // {"tags":null} on UPDATE is the delete verb, not a non-array value: it rides the
        // wire intact for the server to fold.
        let mut params = empty_update_params("foo");
        params.open_meta = Some(r#"{"tags":null}"#);
        let built = build_open_meta_for_update(&params).expect("the delete verb is sent");
        assert_eq!(
            built,
            Some(serde_json::json!({"tags": null})),
            "the verb rides the wire intact"
        );
    }

    #[test]
    fn strip_open_meta_nulls_keeps_the_set_half_and_a_non_object() {
        let stripped = strip_open_meta_nulls(&serde_json::json!({
            "tags": null,
            "marker": "keep",
            "date": null
        }));
        assert_eq!(
            stripped,
            serde_json::json!({ "marker": "keep" }),
            "nulls dropped, set values kept in order"
        );
        // A non-object passes through untouched.
        assert_eq!(
            strip_open_meta_nulls(&serde_json::json!("[1]")),
            serde_json::json!("[1]")
        );
    }

    /// The refusal names the flag the caller actually typed.
    ///
    /// Both channels share one parser, so the flag name is a parameter rather than a
    /// literal — and a shared parser that hardcodes one caller's flag sends everyone who
    /// mistypes `--open-meta-add` to look at `--open-meta`.
    #[test]
    fn a_malformed_open_tier_flag_is_refused_under_its_own_name() {
        let err = parse_open_meta_flag("--open-meta-add", "{not json").expect_err("malformed");
        let msg = err.to_string();
        assert!(
            msg.contains("--open-meta-add"),
            "the refusal must name --open-meta-add, not the flag it shares a parser with. \
             Got: {msg}"
        );
        let err = parse_open_meta_flag("--open-meta-add", "42").expect_err("scalar");
        assert!(err.to_string().contains("--open-meta-add"));
    }

    /// The two open-tier channels stay separate all the way to the wire.
    ///
    /// This replaces `build_open_meta_for_update_merges_explicit_over_list_flags`, which
    /// asserted the merge that WAS the data-loss bug: folding `--tags` into `open_meta`
    /// made it a key-level replace, so adding one tag destroyed the rest. The test is
    /// rewritten rather than deleted because the merge it pinned is precisely what must
    /// never come back — a deleted test leaves nothing standing between here and it.
    #[test]
    fn list_flags_and_explicit_open_meta_travel_on_separate_channels() {
        let mut params = empty_update_params("foo");
        let tags = vec!["a".to_string(), "b".to_string()];
        params.tags = &tags;
        params.open_meta = Some(r#"{"marker":"x"}"#);

        let replace = build_open_meta_for_update(&params)
            .expect("ok")
            .expect("some open_meta");
        assert_eq!(replace.get("marker"), Some(&serde_json::json!("x")));
        assert!(
            replace.get("tags").is_none(),
            "--tags must NOT ride the replace channel; that is what destroyed sibling \
             tags. Got: {replace}"
        );

        let add = build_open_meta_add_for_update(&params)
            .expect("ok")
            .expect("some open_meta_add");
        assert_eq!(add.get("tags"), Some(&serde_json::json!(["a", "b"])));
        assert!(
            add.get("marker").is_none(),
            "--open-meta must NOT ride the add channel; it is the only way to replace \
             or clear a list. Got: {add}"
        );
    }

    /// The add channel is absent when neither door was used, so a frontmatter-only
    /// update PATCHes nothing on the open tier.
    #[test]
    fn open_meta_add_is_none_without_list_flags() {
        let mut params = empty_update_params("foo");
        params.open_meta = Some(r#"{"marker":"x"}"#);
        assert!(build_open_meta_add_for_update(&params)
            .expect("ok")
            .is_none());
    }

    /// Each relationship flag writes the key the open tier is read by, and nothing else.
    ///
    /// Two readers, both checked: the `ResourceRelationships` projection, which is what the
    /// open tier's edges are read through, and the canonical names in
    /// `KNOWN_OPEN_FIELDS`. A key that is only an alias there (`depends-on`) is accepted on
    /// write and then read by nothing — `--depends-on` wrote exactly that, so the needs it
    /// added were invisible to the coordination convention that reads `depends_on`.
    #[test]
    fn open_meta_flags_write_the_keys_the_open_tier_is_read_by() {
        type Pick = fn(&temper_core::types::graph::ResourceRelationships) -> &Vec<String>;
        type Set = for<'a> fn(&mut UpdateParams<'a>, &'a [String]);
        let cases: [(&str, Set, Pick); 6] = [
            ("relates_to", |p, v| p.relates_to = v, |r| &r.relates_to),
            ("references", |p, v| p.references = v, |r| &r.references),
            ("depends_on", |p, v| p.depends_on = v, |r| &r.depends_on),
            ("extends", |p, v| p.extends = v, |r| &r.extends),
            ("preceded_by", |p, v| p.preceded_by = v, |r| &r.preceded_by),
            (
                "derived_from",
                |p, v| p.derived_from = v,
                |r| &r.derived_from,
            ),
        ];
        let value = vec!["01a1d4a2-080b-77cf-840f-ab72e634bc8f".to_string()];
        for (key, set, pick) in cases {
            let mut params = empty_update_params("foo");
            set(&mut params, &value);
            let add = build_open_meta_add_for_update(&params)
                .expect("ok")
                .expect("a relationship flag fills the add channel");

            let keys: Vec<&String> = add.as_object().expect("object").keys().collect();
            assert_eq!(keys, [key], "the flag for `{key}` wrote {add}");
            assert!(
                temper_workflow::frontmatter::KNOWN_OPEN_FIELDS
                    .iter()
                    .any(|f| f.canonical == key),
                "`{key}` must be a canonical open-tier key, not an alias"
            );
            let read: temper_core::types::graph::ResourceRelationships =
                serde_json::from_value(add.clone()).expect("projects");
            assert_eq!(
                pick(&read),
                &value,
                "the edge projection must see what the flag for `{key}` wrote: {add}"
            );
        }
    }

    /// Each reference flag plans the edge of its own relation, to the resource its value names.
    /// That the plan is then asserted against a live API is witnessed by
    /// `each_reference_flag_asserts_its_edge` (`tests/e2e/tests/cli_reference_flags_e2e.rs`).
    #[test]
    fn each_reference_flag_plans_the_edge_of_its_relation() {
        use temper_workflow::types::graph::EdgeType;
        type Set = for<'a> fn(&mut UpdateParams<'a>, &'a [String]);
        let cases: [(Set, EdgeType); 6] = [
            (|p, v| p.relates_to = v, EdgeType::RelatesTo),
            (|p, v| p.references = v, EdgeType::References),
            (|p, v| p.depends_on = v, EdgeType::DependsOn),
            (|p, v| p.extends = v, EdgeType::Extends),
            (|p, v| p.preceded_by = v, EdgeType::PrecededBy),
            (|p, v| p.derived_from = v, EdgeType::DerivedFrom),
        ];
        let uuid = "01a1d4a2-080b-77cf-840f-ab72e634bc8f";
        // The bare UUID and the decorated form name one target, so they plan one edge.
        let value = vec![uuid.to_string(), format!("some-title-{uuid}")];
        let target =
            temper_core::types::ids::ResourceId::from(uuid::Uuid::parse_str(uuid).expect("uuid"));
        for (set, relation) in cases {
            let mut params = empty_update_params("foo");
            set(&mut params, &value);
            assert_eq!(
                reference_edge_plan(&params).expect("plans"),
                vec![ReferenceEdge { relation, target }],
                "the flag for `{relation}`"
            );
        }
        assert!(reference_edge_plan(&empty_update_params("foo"))
            .expect("plans")
            .is_empty());
    }

    /// A value that is not a resource ref is refused, naming the flag, before any write: the
    /// flag can no longer write a key that no edge stands behind.
    #[test]
    fn a_reference_flag_refuses_a_value_that_is_not_a_resource() {
        for bad in ["https://example.com/x", "just-a-slug", ""] {
            let value = vec![bad.to_string()];
            let mut params = empty_update_params("foo");
            params.depends_on = &value;
            match reference_edge_plan(&params) {
                Err(TemperError::BadRequest(m)) => {
                    assert!(m.contains("--depends-on"), "names the flag: {m}");
                    assert!(
                        m.contains("--open-meta-add"),
                        "names the edgeless door: {m}"
                    );
                }
                other => panic!("`{bad}` must be refused as a bad request, got {other:?}"),
            }
        }
    }

    /// A key none of the eight repeatable flags names still reaches the ADD channel,
    /// and reaches ONLY it.
    ///
    /// This is the whole point of the generic door. `reinforced` — a memory's record of
    /// the days it proved load-bearing — is exactly such a key, and before this flag the
    /// only CLI route to it was `--open-meta`, which replaces: one date written over
    /// however many were stored, silently, with a success response. The two halves are
    /// asserted together here because the defect is not "the add channel is empty", it is
    /// "the value went down the destroying one".
    ///
    /// What this test can and cannot see: it pins the ROUTING, which is the half the CLI
    /// owns. That `open_meta_add` then unions server-side rather than replacing is pinned
    /// against a real database by `open_meta_add_unions_instead_of_replacing`
    /// (`temper-services/tests/open_meta_roundtrip_test.rs`).
    #[test]
    fn an_unnamed_key_reaches_the_add_channel_and_never_the_replace_one() {
        let mut params = empty_update_params("foo");
        params.open_meta_add = Some(r#"{"reinforced":["2026-08-02"]}"#);

        let add = build_open_meta_add_for_update(&params)
            .expect("ok")
            .expect("some open_meta_add");
        assert_eq!(
            add.get("reinforced"),
            Some(&serde_json::json!(["2026-08-02"]))
        );

        assert!(
            build_open_meta_for_update(&params).expect("ok").is_none(),
            "--open-meta-add must contribute NOTHING to the replace channel; anything it \
             puts there would overwrite the stored list it exists to preserve"
        );
    }

    /// Where both add-channel doors name one key, the two sets union rather than one
    /// winning — they are two doors onto a single wire field, so a caller who used both
    /// asked for both.
    #[test]
    fn the_two_add_doors_union_on_a_shared_key() {
        let mut params = empty_update_params("foo");
        let tags = vec!["a".to_string(), "b".to_string()];
        params.tags = &tags;
        params.open_meta_add = Some(r#"{"tags":["b","c"],"reinforced":["2026-08-02"]}"#);

        let add = build_open_meta_add_for_update(&params)
            .expect("ok")
            .expect("some open_meta_add");
        assert_eq!(
            add.get("tags"),
            Some(&serde_json::json!(["a", "b", "c"])),
            "a value present on both sides is carried once, in flag-then-generic order"
        );
        assert_eq!(
            add.get("reinforced"),
            Some(&serde_json::json!(["2026-08-02"])),
            "a key only the generic door names survives the union"
        );
    }

    /// The add channel does not judge shape either: the server shape-gates the union it
    /// resolves, so a mis-shaped recognized key arriving by the generic door is sent as typed.
    #[test]
    fn a_misshaped_recognized_key_rides_the_add_wire_unjudged() {
        let mut params = empty_update_params("foo");
        params.open_meta_add = Some(r#"{"tags":[1,2]}"#);
        assert_eq!(
            build_open_meta_add_for_update(&params).expect("the CLI does not refuse shape"),
            Some(serde_json::json!({"tags": [1, 2]}))
        );
    }

    #[test]
    fn build_open_meta_for_update_is_none_when_no_open_tier_input() {
        let params = empty_update_params("foo");
        assert!(build_open_meta_for_update(&params).expect("ok").is_none());
    }

    #[test]
    fn build_open_meta_for_update_propagates_malformed_flag_error() {
        let mut params = empty_update_params("foo");
        params.open_meta = Some("{bad");
        assert!(build_open_meta_for_update(&params).is_err());
    }
}

#[cfg(test)]
mod action_result_tests {
    use temper_core::types::ids::{ContextId, ProfileId, ResourceId};
    use temper_core::types::managed_meta::ManagedMeta;
    use temper_core::types::resource_view::ResourceView;

    use super::{
        render_action_result_with_ref, CreateActionResult, DeleteActionResult, TaskLinkOutcome,
        UpdateActionResult,
    };

    /// Build a minimal `ResourceView` fixture for action result tests.
    pub(super) fn make_resource_row(
        _slug: &str,
        doc_type: &str,
        title: &str,
        context: &str,
    ) -> ResourceView {
        ResourceView {
            body_token: None,
            id: ResourceId(uuid::Uuid::nil()),
            r#ref: String::new(),
            title: title.to_string(),
            origin_uri: "test://origin".to_string(),
            kb_context_id: Some(ContextId(uuid::Uuid::nil())),
            context_name: Some(context.to_string()),
            context_slug: Some(context.to_string()),
            context_owner_ref: Some("@me".to_string()),
            context_ref: None,
            cogmap_id: None,
            cogmap_name: None,
            doc_type_name: doc_type.to_string(),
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
            managed_meta: ManagedMeta::default(),
            open_meta: None,
            content: None,
            embedding_status: None,
            reach: None,
        }
        .with_derived_refs()
    }

    /// Task 9: `CreateActionResult` flattens `ResourceRow` — all wire-type
    /// `create` is a create-style response: it must carry the same decorated `ref` that
    /// `list`/`show`/`search` rows carry, so an agent can address the thing it just made
    /// without a second round-trip. It used to be the only one that didn't.
    #[test]
    fn render_create_action_result_carries_ref() {
        let row = make_resource_row("2026-05-14-test", "task", "Test Task", "temper");
        let result = CreateActionResult {
            status: "ok",
            resource: row,
            edges_asserted: Vec::new(),
            edges_failed: Vec::new(),
            preserved_source: None,
            task_link: None,
        };
        let out = render_action_result_with_ref(&result, crate::format::OutputFormat::Json)
            .expect("json render");
        let v: serde_json::Value = serde_json::from_str(&out).expect("exactly one json document");

        let r = v["ref"].as_str().expect("create response carries a `ref`");
        let id = v["id"].as_str().expect("id");
        assert!(
            r.starts_with("test-task-") && r.ends_with(id),
            "ref is the decorated `sluggify(title)-<uuid>` form: {out}"
        );
    }

    /// `task_link` is absent without `--task`, and with it names its status in the payload —
    /// the JSON alone tells a caller whether the link landed.
    #[test]
    fn render_create_action_result_reports_the_task_link() {
        let row = make_resource_row("s", "session", "A Session", "temper");
        let mut result = CreateActionResult {
            status: "ok",
            resource: row,
            edges_asserted: Vec::new(),
            edges_failed: Vec::new(),
            preserved_source: None,
            task_link: None,
        };
        let out = render_action_result_with_ref(&result, crate::format::OutputFormat::Json)
            .expect("json render");
        let v: serde_json::Value = serde_json::from_str(&out).expect("json");
        assert!(v.get("task_link").is_none(), "absent without --task: {out}");

        result.task_link = Some(TaskLinkOutcome::NotFound {
            requested: "nope".into(),
            detail: "no task matched 'nope'".into(),
        });
        let out = render_action_result_with_ref(&result, crate::format::OutputFormat::Json)
            .expect("json render");
        let v: serde_json::Value = serde_json::from_str(&out).expect("json");
        assert_eq!(
            v["task_link"],
            serde_json::json!({
                "status": "not_found",
                "requested": "nope",
                "detail": "no task matched 'nope'",
            })
        );

        let task_id = uuid::Uuid::now_v7();
        let edge_handle = uuid::Uuid::now_v7();
        result.task_link = Some(TaskLinkOutcome::Linked {
            requested: task_id.to_string(),
            task_id,
            task_ref: format!("t-{task_id}"),
            edge_handle,
        });
        let out = render_action_result_with_ref(&result, crate::format::OutputFormat::Json)
            .expect("json render");
        let v: serde_json::Value = serde_json::from_str(&out).expect("json");
        assert_eq!(v["task_link"]["status"], "linked");
        assert_eq!(v["task_link"]["task_id"], task_id.to_string());
        assert_eq!(v["task_link"]["edge_handle"], edge_handle.to_string());

        result.task_link = Some(TaskLinkOutcome::AssertFailed {
            requested: "t".into(),
            task_id,
            task_ref: format!("t-{task_id}"),
            detail: "boom".into(),
        });
        let out = render_action_result_with_ref(&result, crate::format::OutputFormat::Json)
            .expect("json render");
        let v: serde_json::Value = serde_json::from_str(&out).expect("json");
        assert_eq!(
            v["task_link"],
            serde_json::json!({
                "status": "assert_failed",
                "requested": "t",
                "task_id": task_id.to_string(),
                "task_ref": format!("t-{task_id}"),
                "detail": "boom",
            })
        );
    }

    #[test]
    fn render_update_action_result_carries_ref() {
        let row = make_resource_row("2026-05-14-test", "task", "Test Task", "temper");
        let result = UpdateActionResult {
            status: "ok",
            resource: row,
            edges_asserted: Vec::new(),
        };
        let out = render_action_result_with_ref(&result, crate::format::OutputFormat::Json)
            .expect("json render");
        let v: serde_json::Value = serde_json::from_str(&out).expect("exactly one json document");
        assert!(
            v["ref"].as_str().is_some(),
            "update response carries a `ref`: {out}"
        );
    }

    /// fields appear at the top level alongside `status`. The old per-doctype
    /// `temper-slug` / `temper-title` keys must not appear.
    #[test]
    fn render_create_action_result_json_is_flat() {
        let row = make_resource_row("2026-05-14-test", "task", "Test Task", "temper");
        let result = CreateActionResult {
            status: "ok",
            resource: row,
            edges_asserted: Vec::new(),
            edges_failed: Vec::new(),
            preserved_source: None,
            task_link: None,
        };
        let out =
            crate::format::render(&result, crate::format::OutputFormat::Json).expect("json render");

        // status and flattened wire fields at top level.
        assert!(out.contains("\"status\": \"ok\""), "status missing: {out}");
        assert!(out.contains("\"title\""), "title missing: {out}");
        assert!(
            out.contains("\"context_name\""),
            "context_name missing: {out}"
        );
        assert!(
            out.contains("\"doc_type_name\""),
            "doc_type_name missing: {out}"
        );

        // Old per-doctype keys must not appear.
        assert!(
            !out.contains("temper-slug"),
            "legacy temper-slug key must not appear: {out}"
        );
        assert!(
            !out.contains("temper-title"),
            "legacy temper-title key must not appear: {out}"
        );
        assert!(
            !out.contains("temper-context"),
            "legacy temper-context key must not appear: {out}"
        );
    }

    /// Flat shape works for all doctypes — research previously used a
    /// distinct `project` key; now `context_name` is the wire field.
    #[test]
    fn render_create_action_result_research_uses_wire_context_name() {
        let row = make_resource_row(
            "2026-05-14-my-research",
            "research",
            "My Research",
            "temper",
        );
        let result = CreateActionResult {
            status: "ok",
            resource: row,
            edges_asserted: Vec::new(),
            edges_failed: Vec::new(),
            preserved_source: None,
            task_link: None,
        };
        let out =
            crate::format::render(&result, crate::format::OutputFormat::Json).expect("json render");

        // Wire field name, not legacy `project`.
        assert!(
            out.contains("\"context_name\""),
            "context_name missing: {out}"
        );
        assert!(
            !out.contains("\"project\""),
            "legacy project key must not appear: {out}"
        );
    }

    /// `UpdateActionResult` has the same flat shape as `CreateActionResult`.
    #[test]
    fn render_update_action_result_json_is_flat() {
        let mut row = make_resource_row("my-task", "task", "My Task", "temper");
        row.body_hash = Some("sha256:abc".to_string());
        let result = UpdateActionResult {
            status: "ok",
            resource: row,
            edges_asserted: Vec::new(),
        };
        let out =
            crate::format::render(&result, crate::format::OutputFormat::Json).expect("json render");

        assert!(out.contains("\"status\": \"ok\""), "status missing: {out}");
        assert!(
            out.contains("\"doc_type_name\""),
            "doc_type_name missing: {out}"
        );
        // body_hash is now visible (was hidden in the old { temper-slug, content_hash } shape).
        assert!(
            out.contains("body_hash"),
            "body_hash should appear in wire passthrough: {out}"
        );
        // Old bespoke key must not appear.
        assert!(
            !out.contains("content_hash"),
            "legacy content_hash key must not appear as a separate top-level field: {out}"
        );
    }

    /// `DeleteActionResult` emits `{ status, slug, doc_type }`.
    #[test]
    fn render_delete_action_result_json_includes_slug_and_doc_type() {
        let result = DeleteActionResult {
            status: "ok",
            slug: "test-slug".to_string(),
            doc_type: "task".to_string(),
        };
        let out =
            crate::format::render(&result, crate::format::OutputFormat::Json).expect("json render");

        assert!(out.contains("\"status\": \"ok\""), "status missing: {out}");
        assert!(
            out.contains("\"slug\": \"test-slug\""),
            "slug missing: {out}"
        );
        assert!(
            out.contains("\"doc_type\": \"task\""),
            "doc_type missing: {out}"
        );
    }
}

#[cfg(test)]
mod from_flag_tests {
    use std::io::Cursor;

    use super::*;

    /// Stdin-readiness probe stand-in: input is ready to read (a genuine pipe, or EOF).
    fn ready() -> bool {
        true
    }
    /// Stdin-readiness probe stand-in: stdin is open but idle (no input ready).
    fn idle() -> bool {
        false
    }

    #[tokio::test]
    async fn from_and_body_are_mutually_exclusive() {
        // resolve_from_input errors when both --from and --body are provided.
        let err = resolve_from_input(
            Some("/tmp/x.md"),
            Some("@body.md"),
            true,
            Cursor::new(b""),
            ready,
        )
        .await
        .expect_err("should error on mutex");
        assert!(
            format!("{err}").contains("--from cannot be combined with --body"),
            "got: {err}"
        );
    }

    #[tokio::test]
    async fn from_with_a_genuinely_piped_body_errors() {
        // A non-TTY stdin that actually carries bytes IS a real --from/--body collision.
        let err = resolve_from_input(
            Some("/tmp/x.md"),
            None,
            /*stdin_is_tty:*/ false,
            Cursor::new(b"# piped body"),
            ready,
        )
        .await
        .expect_err("should error on a real piped body");
        assert!(format!("{err}").contains("piped stdin body"), "got: {err}");
    }

    #[tokio::test]
    async fn from_with_idle_non_tty_stdin_is_allowed() {
        // The issue #420 item 1 regression: an open-but-idle non-TTY stdin (the agent/CI
        // case) must NOT be treated as a conflict. The probe reports not-ready, so stdin is
        // never read — we fall through to the path check (which errors for a different,
        // expected reason, proving the stdin gate was passed).
        let err = resolve_from_input(
            Some("/tmp/definitely_does_not_exist_420.md"),
            None,
            /*stdin_is_tty:*/ false,
            Cursor::new(b"# would block in prod / must be ignored"),
            idle,
        )
        .await
        .expect_err("should reach the path check");
        assert!(
            format!("{err}").contains("--from path does not exist"),
            "idle non-TTY stdin must pass the gate, not error as a conflict; got: {err}"
        );
    }

    #[tokio::test]
    async fn from_with_eof_stdin_is_allowed() {
        // `< /dev/null`: the probe reports ready (EOF), but the read drains to empty, so it is
        // not a conflict. This is the exact case the issue calls out as wrongly rejected.
        let err = resolve_from_input(
            Some("/tmp/definitely_does_not_exist_420.md"),
            None,
            /*stdin_is_tty:*/ false,
            Cursor::new(b""),
            ready,
        )
        .await
        .expect_err("should reach the path check");
        assert!(
            format!("{err}").contains("--from path does not exist"),
            "empty (EOF) non-TTY stdin must pass the gate; got: {err}"
        );
    }

    #[tokio::test]
    async fn from_file_uri_resolves_to_a_local_file() {
        // `--from` is forgiving about the file:// spelling: it decodes to the local path
        // (percent-escapes included — note the space in the filename) and reads it like any
        // other local file, converging with the plain-path branch.
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("from source.md");
        std::fs::write(&file, "# hello from a file uri").unwrap();
        let uri = url::Url::from_file_path(&file).unwrap().to_string();
        assert!(
            uri.starts_with("file://") && uri.contains("%20"),
            "sanity: {uri}"
        );

        let body = resolve_from_input(Some(&uri), None, true, Cursor::new(b""), ready)
            .await
            .expect("file:// URI should resolve to the local file")
            .expect("should return a body");
        assert!(body.contains("hello from a file uri"), "got: {body}");
    }

    #[tokio::test]
    async fn from_a_pdf_with_no_text_layer_refuses_rather_than_ingesting_nothing() {
        // A scanned / image-only PDF is structurally valid, so the extractor opens it happily and
        // returns Ok("") — it has no text to give. That empty body used to flow straight through:
        // it was filtered to None and the backend synthesized `# {title}` in its place, so the
        // command exited 0, printed a ref, and stored a title-only resource. The document was
        // silently gone. Refuse instead — a knowledge base must not swallow a document (#420).
        //
        // The fixture is a valid one-page PDF with no text operators. It must fail HERE, on the
        // empty extraction — not as a parse error, which would make this test pass for the wrong
        // reason.
        let pdf = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/no-text-layer.pdf");
        let err = resolve_from_input(
            Some(pdf.to_str().unwrap()),
            None,
            /*stdin_is_tty:*/ true,
            Cursor::new(b""),
            ready,
        )
        .await
        .expect_err("a PDF with no text layer must not ingest as an empty body");

        let msg = format!("{err}");
        assert!(
            msg.contains("no text"),
            "must say the PDF had no text to extract, got: {msg}"
        );
        assert!(
            msg.contains("no-text-layer.pdf"),
            "must name the offending file, got: {msg}"
        );
        assert!(
            msg.contains("ocrmypdf"),
            "must point at a way forward (OCR), got: {msg}"
        );
    }

    #[tokio::test]
    async fn from_missing_file_uri_reports_path_not_found() {
        // A file:// URI that resolves to a non-existent path gets the normal path-not-found
        // error — not a bespoke "file:// not accepted" rejection.
        let err = resolve_from_input(
            Some("file:///tmp/definitely_does_not_exist_420.md"),
            None,
            /*stdin_is_tty:*/ true,
            Cursor::new(b""),
            ready,
        )
        .await
        .expect_err("should error on the missing resolved path");
        assert!(format!("{err}").contains("does not exist"), "got: {err}");
    }

    #[tokio::test]
    async fn from_path_does_not_exist_errors() {
        // resolve_from_input errors when the path doesn't exist.
        let err = resolve_from_input(
            Some("/tmp/definitely_does_not_exist_ch7.md"),
            None,
            true,
            Cursor::new(b""),
            ready,
        )
        .await
        .expect_err("should error on missing path");
        assert!(
            format!("{err}").contains("--from path does not exist"),
            "got: {err}"
        );
    }
}

#[cfg(test)]
mod resource_list_render_tests {
    use temper_core::types::ids::{ContextId, ProfileId, ResourceId};
    use temper_core::types::managed_meta::ManagedMeta;
    use temper_core::types::resource_view::ResourceView;

    /// Task 7: verify that `render()` passthrough includes internal wire fields
    /// like `body_hash` that the old `row_to_frontmatter_value` + `render_server_rows`
    /// path deliberately dropped. This is the canary for the breaking change.
    #[test]
    fn render_resource_list_json_passes_wire_type_with_internals() {
        let rows: Vec<ResourceView> = vec![ResourceView {
            body_token: None,
            id: ResourceId(uuid::Uuid::nil()),
            r#ref: String::new(),
            title: "Test Resource".to_string(),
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
            created: chrono::DateTime::from_timestamp(0, 0).unwrap(),
            updated: chrono::DateTime::from_timestamp(0, 0).unwrap(),
            changed_by_me_at: None,
            body_hash: Some("abc123deadbeef".to_string()),
            ingest_state: Some(temper_core::types::resource::IngestState::Complete),
            ingest_ended: None,
            body_storage: Some(temper_core::types::resource::BodyStorage::Derived),
            bytes_merkle: None,
            byte_blocks: None,
            managed_meta: ManagedMeta::default(),
            open_meta: None,
            content: None,
            reach: None,
            embedding_status: None,
        }
        .with_derived_refs()];

        let out =
            crate::format::render(&rows, crate::format::OutputFormat::Json).expect("json render");

        // The whole point of Task 7 is that internal fields are now visible.
        // body_hash is the canary; if the old re-shaping survives anywhere, this fails.
        assert!(
            out.contains("body_hash") || out.contains("\"body_hash\""),
            "body_hash should appear in passthrough JSON: {out}"
        );
        // Old frontmatter keys must NOT appear — they were the re-shaped output.
        assert!(
            !out.contains("temper-slug"),
            "re-shaped temper-slug key must not appear in wire passthrough: {out}"
        );
        assert!(
            !out.contains("temper-title"),
            "re-shaped temper-title key must not appear in wire passthrough: {out}"
        );
        // The actual wire field names should be present.
        assert!(
            out.contains("\"title\""),
            "wire field 'title' missing: {out}"
        );
        assert!(
            out.contains("\"doc_type_name\""),
            "wire field 'doc_type_name' missing: {out}"
        );
    }
}

/// Tests for the `EdgesReport` struct and its render path.
#[cfg(test)]
mod edges_report_tests {
    use super::EdgesReport;
    use temper_core::types::blob::BlobRelationEdgeDirection;
    use temper_core::types::graph::{EdgeKind, Polarity};
    use temper_core::types::ids::EdgeId;
    use temper_workflow::types::graph::GraphEdgeRow;

    fn make_edge(direction: BlobRelationEdgeDirection, label: &str) -> GraphEdgeRow {
        GraphEdgeRow {
            edge_id: EdgeId::from(uuid::Uuid::nil()),
            peer_table: "kb_resources".to_string(),
            peer_id: uuid::Uuid::nil(),
            peer_title: Some("Peer Title".to_string()),
            peer_slug: Some("peer-slug".to_string()),
            edge_kind: EdgeKind::Express,
            polarity: Polarity::Forward,
            label: label.to_string(),
            direction,
            weight: 1.0,
            created: chrono::DateTime::from_timestamp(0, 0).unwrap(),
        }
    }

    #[test]
    fn render_edges_report_json_passthrough() {
        let report = EdgesReport {
            outgoing: vec![make_edge(BlobRelationEdgeDirection::Outgoing, "depends_on")],
            incoming: vec![make_edge(BlobRelationEdgeDirection::Incoming, "blocks")],
        };
        let out =
            crate::format::render(&report, crate::format::OutputFormat::Json).expect("json render");
        assert!(
            out.contains("\"outgoing\""),
            "json should have outgoing key: {out}"
        );
        assert!(
            out.contains("\"incoming\""),
            "json should have incoming key: {out}"
        );
        assert!(
            out.contains("\"depends_on\""),
            "outgoing label should appear: {out}"
        );
        assert!(
            out.contains("\"blocks\""),
            "incoming label should appear: {out}"
        );
    }

    #[test]
    fn render_edges_report_empty_emits_empty_arrays() {
        let report = EdgesReport {
            outgoing: vec![],
            incoming: vec![],
        };
        let out =
            crate::format::render(&report, crate::format::OutputFormat::Json).expect("json render");
        assert!(
            out.contains("\"outgoing\": []"),
            "empty outgoing should be []: {out}"
        );
        assert!(
            out.contains("\"incoming\": []"),
            "empty incoming should be []: {out}"
        );
    }
}

/// Tests for the `session::show` migration — verifies that the render path
/// uses `render_resource_show` and produces the correct json|toon shapes
/// given a session-shaped metadata fixture.
#[cfg(test)]
mod session_show_render_tests {
    #[test]
    fn render_resource_show_session_json_includes_content_key() {
        // Simulate the metadata shape emitted by `session::show` after
        // migrating to `render_resource_show`. The session row serializes to
        // a `ResourceRow`-shaped value; the body becomes `content`.
        let metadata = serde_json::json!({
            "slug": "2026-05-26-daily-standup",
            "title": "Daily Standup",
            "doc_type_name": "session",
            "context_name": "temper",
        });
        let body = "# Daily Standup\n\nToday's notes.\n";
        let out =
            crate::format::render_resource_show(&metadata, body, crate::format::OutputFormat::Json)
                .expect("json render");
        assert!(
            out.contains("\"content\""),
            "json composite must have content key: {out}"
        );
        assert!(
            out.contains("Today's notes"),
            "json must embed the body: {out}"
        );
        assert!(
            out.contains("\"doc_type_name\""),
            "metadata fields must be preserved: {out}"
        );
    }

    #[test]
    fn render_resource_show_session_toon_emits_frontmatter_then_body() {
        let metadata = serde_json::json!({
            "slug": "2026-05-26-daily-standup",
            "title": "Daily Standup",
        });
        let body = "# Daily Standup\n\nToday's notes.\n";
        let out =
            crate::format::render_resource_show(&metadata, body, crate::format::OutputFormat::Toon)
                .expect("toon render");
        assert!(
            out.starts_with("---\n"),
            "toon must open with frontmatter: {out}"
        );
        assert!(
            out.contains("Daily Standup"),
            "toon must include body: {out}"
        );
    }
}

#[cfg(test)]
mod resource_show_render_tests {
    #[test]
    fn render_resource_show_toon_emits_frontmatter_then_body() {
        let metadata = serde_json::json!({
            "temper-title": "Hello",
            "temper-slug": "hello",
        });
        let body = "# Hello\n\nBody text.\n";
        let out =
            crate::format::render_resource_show(&metadata, body, crate::format::OutputFormat::Toon)
                .expect("toon render");
        assert!(
            out.starts_with("---\n"),
            "toon should start with frontmatter fence: {out}"
        );
        assert!(out.contains("# Hello"), "toon body missing: {out}");
        assert!(
            out.contains("temper-title"),
            "frontmatter title missing: {out}"
        );
    }

    #[test]
    fn render_resource_show_json_emits_composite() {
        let metadata = serde_json::json!({
            "slug": "hello",
            "title": "Hello",
        });
        let body = "# Hello\n\nBody text.\n";
        let out =
            crate::format::render_resource_show(&metadata, body, crate::format::OutputFormat::Json)
                .expect("json render");
        assert!(
            out.contains("\"content\""),
            "json should have content key: {out}"
        );
        assert!(out.contains("# Hello"), "body should be embedded: {out}");
        assert!(
            out.contains("\"slug\""),
            "metadata should be preserved: {out}"
        );
    }
}

#[cfg(test)]
mod list_section_projection_tests {
    use temper_core::projection::apply_top_level_filter;

    #[test]
    fn list_meta_filter_applies_per_row_and_preserves_envelope() {
        // Build a stub meta-list envelope. Rows are `ResourceView`-shaped (identity plus
        // both tiers), so they carry `title`/`doc_type_name` too.
        let envelope = serde_json::json!({
            "rows": [
                {
                    "id": "11111111-1111-1111-1111-111111111111",
                    "title": "Alpha",
                    "doc_type_name": "task",
                    "managed_meta": {"stage": "in-progress"},
                    "open_meta": {"tags": []}
                },
                {
                    "id": "22222222-2222-2222-2222-222222222222",
                    "title": "Beta",
                    "doc_type_name": "task",
                    "managed_meta": {"stage": "done"},
                    "open_meta": null
                }
            ],
            "total": 2,
            "facets": {"doc_type": {"task": 2}}
        });

        // Filter the rows array (the action layer will apply the filter
        // to envelope.rows specifically, not to the whole envelope).
        let rows = envelope.get("rows").cloned().expect("rows");
        let filtered_rows =
            apply_top_level_filter(rows, &["managed_meta".to_string()], "id").expect("filter");

        // Each row should have only id + managed_meta
        let arr = filtered_rows.as_array().expect("array");
        assert_eq!(arr.len(), 2);
        for row in arr {
            assert!(row.get("id").is_some(), "anchor missing in {row}");
            assert!(
                row.get("managed_meta").is_some(),
                "managed_meta missing in {row}"
            );
            assert!(
                row.get("open_meta").is_none(),
                "open_meta should be dropped"
            );
            assert!(
                row.get("title").is_none(),
                "title should be dropped by --fields managed_meta"
            );
        }
    }
}

#[cfg(test)]
mod inject_ref_tests {
    #[test]
    fn inject_ref_adds_decorated_form_from_title_and_id() {
        let mut row = serde_json::json!({
            "id": "019e84ab-26ba-7560-9d34-c60d74a9fbe2",
            "title": "My Task",
        });
        super::inject_ref(&mut row);
        assert_eq!(
            row.get("ref").and_then(|v| v.as_str()),
            Some("my-task-019e84ab-26ba-7560-9d34-c60d74a9fbe2")
        );
    }

    /// A titleless row gets no `ref` rather than a fabricated `-<uuid>` one. Surfaced by the
    /// #330 differential e2e: the malformed ref made the then-`--meta-only` projection
    /// disagree with the full `show` on the same key.
    #[test]
    fn inject_ref_skips_rows_without_a_title() {
        let mut row = serde_json::json!({
            "id": "019e84ab-26ba-7560-9d34-c60d74a9fbe2",
            "managed_meta": {},
        });
        super::inject_ref(&mut row);
        assert!(
            row.get("ref").is_none(),
            "no title means no decorated ref: {row}"
        );
    }
}

#[cfg(test)]
mod show_projection_tests {
    use temper_core::projection::apply_top_level_filter;
    use temper_core::types::managed_meta::ManagedMeta;
    use temper_core::types::resource_view::ResourceView;

    fn fake_meta_response() -> ResourceView {
        ResourceView {
            managed_meta: ManagedMeta {
                stage: Some("in-progress".to_string()),
                ..Default::default()
            },
            open_meta: Some(serde_json::json!({"tags": ["x"]})),
            ..super::action_result_tests::make_resource_row("s", "task", "A Task", "temper")
        }
    }

    #[test]
    fn show_fields_filter_preserves_anchor_and_managed_meta_only() {
        let response = fake_meta_response();
        let value = serde_json::to_value(&response).expect("serialize");
        let filtered =
            apply_top_level_filter(value, &["managed_meta".to_string()], "id").expect("filter");
        assert!(filtered.get("id").is_some(), "anchor missing");
        assert!(
            filtered.get("managed_meta").is_some(),
            "managed_meta missing"
        );
        assert!(
            filtered.get("open_meta").is_none(),
            "open_meta should be filtered out"
        );
    }

    #[test]
    fn show_no_fields_returns_full_response() {
        let response = fake_meta_response();
        let value = serde_json::to_value(&response).expect("serialize");
        let unfiltered = apply_top_level_filter(value.clone(), &[], "id").expect("filter");
        assert_eq!(unfiltered, value);
    }
}

/// Tests for `build_show_document` — the pure builder that folds `--edges`
/// and `--provenance` sections into the resource's JSON document so `show`
/// prints exactly once. See PR #330: `--edges`/`--provenance` used to each
/// print their own JSON document, so a single `json.load()` raised
/// `Extra data`.
#[cfg(test)]
mod build_show_document_tests {
    use super::{build_show_document, EdgesReport};

    #[test]
    fn build_show_document_folds_edges_and_provenance_into_one_object() {
        let metadata = serde_json::json!({
            "id": "11111111-1111-1111-1111-111111111111",
            "title": "A Node",
        });
        let edges = EdgesReport {
            outgoing: vec![],
            incoming: vec![],
        };
        let lineage = temper_core::types::lineage::ResourceLineage {
            resource_id: uuid::Uuid::nil(),
            ancestors: vec![],
            descendants: vec![],
        };

        let doc = build_show_document(
            metadata,
            Some("# body\n"),
            Some(edges),
            Some(lineage),
            Some(vec![]),
        )
        .expect("build show document");

        // One document: content, edges, lineage, and provenance all hang off the resource object.
        assert_eq!(doc["title"], "A Node");
        assert_eq!(doc["content"], "# body\n");
        assert!(doc["edges"]["outgoing"].is_array(), "edges folded: {doc}");
        assert!(doc["edges"]["incoming"].is_array(), "edges folded: {doc}");
        assert!(
            doc["lineage"]["ancestors"].is_array(),
            "lineage folded: {doc}"
        );
        assert!(
            doc["lineage"]["descendants"].is_array(),
            "lineage folded: {doc}"
        );
        assert!(doc["provenance"].is_array(), "provenance folded: {doc}");

        // And it round-trips through a single `serde_json::from_str` with no trailing data.
        let rendered = serde_json::to_string_pretty(&doc).expect("render");
        let _: serde_json::Value = serde_json::from_str(&rendered).expect("exactly one document");
    }

    #[test]
    fn build_show_document_omits_absent_sections() {
        let metadata = serde_json::json!({ "id": "11111111-1111-1111-1111-111111111111" });
        let doc = build_show_document(metadata, Some("b"), None, None, None)
            .expect("build show document");

        assert_eq!(doc["content"], "b");
        assert!(
            doc.get("edges").is_none(),
            "no edges key when not requested: {doc}"
        );
        assert!(
            doc.get("lineage").is_none(),
            "no lineage key when not requested: {doc}"
        );
        assert!(
            doc.get("provenance").is_none(),
            "no provenance key when not requested: {doc}"
        );
    }
}

#[cfg(test)]
mod source_edge_targets_tests {
    use super::source_edge_targets;

    #[test]
    fn source_edge_targets_selects_only_resource_sources() {
        use temper_core::types::provenance::ProvenanceSource;

        let a = uuid::Uuid::from_u128(1);
        let b = uuid::Uuid::from_u128(2);
        let sources = vec![
            ProvenanceSource::Resource(a),
            ProvenanceSource::Remote("https://example.com/post".to_string()),
            ProvenanceSource::Resource(b),
            ProvenanceSource::Event(uuid::Uuid::from_u128(3)),
        ];

        let targets = source_edge_targets(&sources);

        // Remote URLs and event ids have no resource target — they cannot become edges.
        assert_eq!(targets, vec![a, b]);
    }

    #[test]
    fn source_edge_targets_is_empty_without_resource_sources() {
        use temper_core::types::provenance::ProvenanceSource;
        let sources = vec![ProvenanceSource::Remote("https://x.test".to_string())];
        assert!(source_edge_targets(&sources).is_empty());
    }
}

#[cfg(test)]
mod anchor_set_tests {
    use super::{anchor_blocks_for_target, anchored_at_values};
    use temper_core::types::facet_requests::AnchorAddress;
    use temper_core::types::provenance::BlockProvenanceRow;

    fn row(block: u128, kind: &str, source: u128, is_carried: bool) -> BlockProvenanceRow {
        BlockProvenanceRow {
            block_id: uuid::Uuid::from_u128(block),
            block_seq: 0,
            source_kind: kind.to_string(),
            source_id: uuid::Uuid::from_u128(source),
            source_uri: None,
            accretion_seq: 0,
            contributed_by_event_id: uuid::Uuid::from_u128(999),
            created: chrono::Utc::now(),
            is_carried,
        }
    }

    /// The anchor set is exactly the target's `resource`-kind rows: remote and event rows are
    /// not edge targets, and an event row whose id happens to equal the target's id does not
    /// count — the kind guard states the intent, never a bare id match.
    #[test]
    fn the_anchor_set_is_exactly_the_targets_resource_rows() {
        let target = uuid::Uuid::from_u128(1);
        let rows = vec![
            row(10, "resource", 1, false),
            row(11, "remote", 77, false),
            row(12, "resource", 2, false),
            row(13, "event", 1, false),
        ];

        let blocks = anchor_blocks_for_target(&rows, target);

        assert_eq!(blocks, vec![uuid::Uuid::from_u128(10)]);
    }

    /// D-B4's bite: `is_carried` marks partial coverage, not exclusion. A loop that skipped
    /// carried rows would silently qualify less than the edge asserts.
    #[test]
    fn carried_rows_are_anchored_like_direct_ones() {
        let target = uuid::Uuid::from_u128(1);
        let rows = vec![row(10, "resource", 1, true), row(11, "resource", 1, true)];

        let blocks = anchor_blocks_for_target(&rows, target);

        assert_eq!(
            blocks,
            vec![uuid::Uuid::from_u128(10), uuid::Uuid::from_u128(11)]
        );
    }

    /// One address per block (D-B1): a block carrying the source's attribution at two
    /// accretion rows anchors once.
    #[test]
    fn one_anchor_per_block_even_when_accretion_names_the_source_twice() {
        let target = uuid::Uuid::from_u128(1);
        let rows = vec![row(10, "resource", 1, false), row(10, "resource", 1, true)];

        let blocks = anchor_blocks_for_target(&rows, target);

        assert_eq!(blocks, vec![uuid::Uuid::from_u128(10)]);
    }

    /// The keyed write's value object is the one declared shape — exactly two keys, the
    /// source endpoint, and a canonical `<resource>#<block>` address that parses back to the
    /// halves it was built from. Anything else the shared dispatch refuses.
    #[test]
    fn the_loops_value_object_is_the_declared_anchor_shape() {
        let created = uuid::Uuid::from_u128(5);
        let block = uuid::Uuid::from_u128(6);

        let values = anchored_at_values(created, block);

        assert_eq!(values.len(), 2, "exactly endpoint + address: {values:?}");
        assert_eq!(values["endpoint"], "source");
        let address = values["address"].as_str().expect("an address string");
        let parsed = AnchorAddress::parse(address).expect("the canonical form parses");
        assert_eq!(parsed.resource, created);
        assert_eq!(parsed.block, block);
    }
}

#[cfg(test)]
mod split_block_address_tests {
    use super::split_block_address;

    #[test]
    fn the_composed_form_splits_at_the_first_hash() {
        let (r, b) = split_block_address(
            "01890a5d-ac96-774b-bcce-b302099a8057#019f0000-0000-7000-8000-000000000001",
            None,
        )
        .unwrap();
        assert_eq!(r, "01890a5d-ac96-774b-bcce-b302099a8057");
        assert_eq!(b, Some("019f0000-0000-7000-8000-000000000001"));
    }

    #[test]
    fn the_hashless_ref_passes_through_with_its_block_argument() {
        let (r, b) = split_block_address(
            "01890a5d-ac96-774b-bcce-b302099a8057",
            Some("019f0000-0000-7000-8000-000000000001"),
        )
        .unwrap();
        assert_eq!(r, "01890a5d-ac96-774b-bcce-b302099a8057");
        assert_eq!(b, Some("019f0000-0000-7000-8000-000000000001"));
    }

    #[test]
    fn the_composed_and_separate_forms_are_mutually_exclusive() {
        assert!(split_block_address("res#block", Some("block")).is_err());
    }

    #[test]
    fn an_incomplete_composed_address_is_an_input_error() {
        assert!(split_block_address("#019f0000-0000-7000-8000-000000000001", None).is_err());
        assert!(split_block_address("01890a5d-ac96-774b-bcce-b302099a8057#", None).is_err());
    }

    #[test]
    fn the_decorated_resource_half_splits_the_same_way() {
        let (r, b) = split_block_address(
            "my-task-01890a5d-ac96-774b-bcce-b302099a8057#019f0000-0000-7000-8000-000000000001",
            None,
        )
        .unwrap();
        assert_eq!(r, "my-task-01890a5d-ac96-774b-bcce-b302099a8057");
        assert_eq!(b, Some("019f0000-0000-7000-8000-000000000001"));
    }

    #[test]
    fn a_second_hash_lands_in_the_block_half_for_uuid_validation_to_reject() {
        let (r, b) =
            split_block_address("01890a5d-ac96-774b-bcce-b302099a8057#block#tail", None).unwrap();
        assert_eq!(r, "01890a5d-ac96-774b-bcce-b302099a8057");
        assert_eq!(b, Some("block#tail"));
        // read_block's uuid validation rejects the tail; the split never guesses.
        assert!(uuid::Uuid::parse_str(b.unwrap()).is_err());
    }

    #[test]
    fn oversized_composed_input_is_capped_before_parsing() {
        let long = format!("01890a5d-ac96-774b-bcce-b302099a8057#{}", "a".repeat(300));
        assert!(split_block_address(&long, None).is_err());
        assert!(split_block_address("res", Some(&"a".repeat(300))).is_err());
    }

    #[test]
    fn a_long_hashless_ref_is_not_capped_the_two_argument_form_keeps_its_prior_behavior() {
        // Decorated refs are unbounded (sluggified titles); the cap governs the composed
        // form only, so the pre-existing form reaches parse_ref unchanged.
        let long = format!("{}-01890a5d-ac96-774b-bcce-b302099a8057", "t".repeat(300));
        let (r, b) =
            split_block_address(&long, Some("019f0000-0000-7000-8000-000000000001")).unwrap();
        assert_eq!(r, long);
        assert!(b.is_some());
    }
}

#[cfg(test)]
mod erased_projection_tests {
    use super::*;
    use temper_core::types::ids::ResourceId;

    /// A projection file for `id` under the `<owner>/<context>/<doctype>/` shape the by-id
    /// remover walks, its stem the decorated ref ending in the uuid.
    fn projection_file(root: &std::path::Path, id: ResourceId) -> std::path::PathBuf {
        let dir = root.join("@me/home/research");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("a-title-{id}.md"));
        std::fs::write(&path, "# body\n").unwrap();
        path
    }

    /// An erasure the server reports for the addressed resource removes its projection, and the
    /// error passes through. FAILS IF the erased arm stops removing.
    #[test]
    fn an_erasure_of_the_addressed_resource_removes_its_projection() {
        let dir = tempfile::TempDir::new().unwrap();
        let id = ResourceId::from(uuid::Uuid::now_v7());
        let file = projection_file(dir.path(), id);

        let e = drop_projection_if_erased(dir.path(), id, TemperError::ResourceErased(id));

        assert!(matches!(e, TemperError::ResourceErased(got) if got == id));
        assert!(!file.exists(), "the erased resource's projection survived");
    }

    /// The id is parsed from the server's sentence; one that names a resource other than the
    /// addressed one licenses no removal — that resource's file stays, and the error still passes
    /// through. FAILS IF the remover sweeps for the reported id without comparing it to
    /// `addressed` (the other resource's file is removed).
    #[test]
    fn an_erasure_naming_another_resource_removes_nothing() {
        let dir = tempfile::TempDir::new().unwrap();
        let addressed = ResourceId::from(uuid::Uuid::now_v7());
        let reported = ResourceId::from(uuid::Uuid::now_v7());
        let reported_file = projection_file(dir.path(), reported);
        let addressed_file = projection_file(dir.path(), addressed);

        let e =
            drop_projection_if_erased(dir.path(), addressed, TemperError::ResourceErased(reported));

        assert!(matches!(e, TemperError::ResourceErased(got) if got == reported));
        assert!(reported_file.exists(), "the reported id's file was removed");
        assert!(
            addressed_file.exists(),
            "the addressed id's file was removed"
        );
    }
}

#[cfg(test)]
mod meta_flag_spelling_tests {
    //! One spelling for the open tier on both meta-writing commands, and `--managed` optional on
    //! `resource meta set`.
    use super::*;
    use crate::cli::{Cli, Commands, ResourceAction, ResourceMetaAction};
    use clap::{CommandFactory, FromArgMatches};

    const REF: &str = "my-task-019e84ab-26ba-7560-9d34-c60d74a9fbe2";
    const OPEN: &str = r#"{"claim_id":"c-1","claimed_at":"2026-12-21T00:00:00Z"}"#;

    fn matches(args: &[&str]) -> clap::ArgMatches {
        Cli::command()
            .try_get_matches_from(args)
            .unwrap_or_else(|e| panic!("{args:?} must parse: {e}"))
    }

    /// The `PUT /meta` request a `resource meta set` command line sends, as JSON.
    fn meta_set_request(args: &[&str]) -> serde_json::Value {
        let cli = Cli::from_arg_matches(&matches(args)).expect("matches convert");
        let Commands::Resource {
            action:
                ResourceAction::Meta {
                    action:
                        ResourceMetaAction::Set {
                            r#ref,
                            managed,
                            open,
                            expect,
                            act,
                        },
                },
        } = cli.command
        else {
            panic!("{args:?} is not `resource meta set`");
        };
        let payload = meta_set_payload(
            temper_workflow::operations::parse_ref(&r#ref).expect("ref"),
            managed.as_deref(),
            &open,
            expect.into_meta_expect().expect("expect"),
            act.into_act_input().expect("act"),
        )
        .expect("payload");
        serde_json::to_value(payload).expect("payload serializes")
    }

    /// `resource meta set --open-meta` is `--open`: the same parse and the same request, guard
    /// and authorship included. FAILS IF the alias is dropped (the second spelling is refused) or
    /// lands on another field.
    #[test]
    fn meta_set_takes_open_meta_as_open() {
        let tail = [
            "--managed",
            r#"{"temper-stage":"in-progress"}"#,
            "--expect-absent",
            "open:claim_id",
            "--correlation",
            "019e84ab-26ba-7560-9d34-c60d74a9fbe3",
        ];
        let line = |flag: &'static str| {
            let mut v = vec!["temper", "resource", "meta", "set", REF, flag, OPEN];
            v.extend(tail);
            v
        };
        assert_eq!(matches(&line("--open")), matches(&line("--open-meta")));
        let request = meta_set_request(&line("--open-meta"));
        assert_eq!(request, meta_set_request(&line("--open")));
        assert_eq!(request["open_meta"]["claim_id"], "c-1");
    }

    /// `resource update --open` is `--open-meta`: the same parse, so the same `open_meta` on the
    /// wire. FAILS IF the alias is dropped or lands on `--open-meta-add`.
    #[test]
    fn update_takes_open_as_open_meta() {
        let line = |flag| ["temper", "resource", "update", REF, flag, OPEN];
        assert_eq!(matches(&line("--open")), matches(&line("--open-meta")));
        let cli = Cli::from_arg_matches(&matches(&line("--open"))).expect("matches convert");
        let Commands::Resource {
            action:
                ResourceAction::Update {
                    open_meta,
                    open_meta_add,
                    ..
                },
        } = cli.command
        else {
            panic!("not `resource update`");
        };
        assert_eq!(open_meta.as_deref(), Some(OPEN));
        assert_eq!(open_meta_add, None);
    }

    /// Omitting `--managed` sends exactly what `--managed '{}'` sends: an empty managed tier,
    /// which the backend's per-key merge writes nothing from. FAILS IF the omitted flag defaults
    /// to any managed key.
    #[test]
    fn meta_set_without_managed_sends_the_empty_managed_tier() {
        let omitted = meta_set_request(&["temper", "resource", "meta", "set", REF, "--open", OPEN]);
        let empty = meta_set_request(&[
            "temper",
            "resource",
            "meta",
            "set",
            REF,
            "--managed",
            "{}",
            "--open",
            OPEN,
        ]);
        assert_eq!(omitted, empty);
        assert_eq!(omitted["managed_meta"], serde_json::json!({}));
    }

    /// `--open` stays required, so a `meta set` naming neither tier is refused before any request,
    /// as it was. FAILS IF `--open` becomes optional by accident.
    #[test]
    fn meta_set_without_open_is_refused() {
        let err = Cli::command()
            .try_get_matches_from(["temper", "resource", "meta", "set", REF])
            .expect_err("no tier named");
        assert_eq!(err.kind(), clap::error::ErrorKind::MissingRequiredArgument);
        assert!(err.to_string().contains("--open"), "{err}");
    }

    /// The aliases are hidden: each command's help names only its own spelling.
    #[test]
    fn the_aliases_stay_out_of_help() {
        let mut cmd = Cli::command();
        let resource = cmd.find_subcommand_mut("resource").expect("resource");
        let update = resource
            .find_subcommand_mut("update")
            .expect("update")
            .render_long_help()
            .to_string();
        assert!(!update.contains("[alias"), "{update}");
        assert!(!update.contains("  --open "), "{update}");
        let set = resource
            .find_subcommand_mut("meta")
            .expect("meta")
            .find_subcommand_mut("set")
            .expect("set")
            .render_long_help()
            .to_string();
        assert!(!set.contains("[alias"), "{set}");
        assert!(!set.contains("--open-meta "), "{set}");
    }
}
