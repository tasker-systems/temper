use clap::{Parser, Subcommand};

/// CLI-local enum mirroring `EdgeKind` for clap `value_enum` parsing.
///
/// Kept in `cli.rs` (not `temper-core`) to avoid adding a `clap` dependency to
/// `temper-core`. Maps to `temper_core::types::graph::EdgeKind` at dispatch time
/// via `From<CliEdgeKind>` in `commands/edge.rs`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum CliEdgeKind {
    Express,
    Contains,
    #[value(name = "leads-to")]
    LeadsTo,
    Near,
}

/// CLI-local enum mirroring `Polarity` for clap `value_enum` parsing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum CliPolarity {
    Forward,
    Inverse,
}

/// CLI-local enum mirroring `ConfidenceBand` for clap `value_enum` parsing.
///
/// Kept in `cli.rs` (not `temper-core`) to avoid adding a `clap` dependency to `temper-core`,
/// mirroring `CliEdgeKind`/`CliPolarity`. Maps to `temper_core::types::ConfidenceBand`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum CliConfidence {
    Tentative,
    Probable,
    Confident,
}

impl From<CliConfidence> for temper_core::types::ConfidenceBand {
    fn from(c: CliConfidence) -> Self {
        use temper_core::types::ConfidenceBand;
        match c {
            CliConfidence::Tentative => ConfidenceBand::Tentative,
            CliConfidence::Probable => ConfidenceBand::Probable,
            CliConfidence::Confident => ConfidenceBand::Confident,
        }
    }
}

/// CLI-local enum mirroring `SortOrder` for clap `value_enum` parsing — the direction of a
/// bounded read. Kept in `cli.rs` (not `temper-core`) to avoid a `clap` dependency there,
/// mirroring `CliEdgeKind`. Maps to `temper_core::types::resource::SortOrder`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum CliSortOrder {
    Asc,
    Desc,
}

impl From<CliSortOrder> for temper_core::types::resource::SortOrder {
    fn from(o: CliSortOrder) -> Self {
        use temper_core::types::resource::SortOrder;
        match o {
            CliSortOrder::Asc => SortOrder::Asc,
            CliSortOrder::Desc => SortOrder::Desc,
        }
    }
}

/// CLI-local enum mirroring `ElementKind` for clap `value_enum` parsing — the
/// element a trail belongs to. Kept in `cli.rs` (not `temper-core`) to avoid a
/// `clap` dependency there, mirroring `CliEdgeKind`/`CliPolarity`. Maps to
/// `temper_core::types::element_trail::ElementKind`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum CliElementKind {
    Node,
    Edge,
}

impl From<CliElementKind> for temper_core::types::element_trail::ElementKind {
    fn from(k: CliElementKind) -> Self {
        use temper_core::types::element_trail::ElementKind;
        match k {
            CliElementKind::Node => ElementKind::Node,
            CliElementKind::Edge => ElementKind::Edge,
        }
    }
}

/// CLI-local enum mirroring `ScrubFieldKind` for clap `value_enum` parsing — the field a field
/// scrub names. Kept in `cli.rs` (not `temper-core`) to avoid a `clap` dependency there, mirroring
/// `CliEdgeKind`. Spelled as the wire spells it (`origin_uri`, not `origin-uri`). Maps to
/// `temper_core::types::erasure::ScrubFieldKind`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum CliScrubField {
    Title,
    #[value(name = "origin_uri")]
    OriginUri,
    Property,
    Properties,
}

impl From<CliScrubField> for temper_core::types::erasure::ScrubFieldKind {
    fn from(f: CliScrubField) -> Self {
        use temper_core::types::erasure::ScrubFieldKind;
        match f {
            CliScrubField::Title => ScrubFieldKind::Title,
            CliScrubField::OriginUri => ScrubFieldKind::OriginUri,
            CliScrubField::Property => ScrubFieldKind::Property,
            CliScrubField::Properties => ScrubFieldKind::Properties,
        }
    }
}

/// A category a person erasure may keep (`temper admin erasure retention`).
#[derive(clap::ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
pub enum CliRetentionCategory {
    StandingReasons,
    GovernanceReasons,
    JoinRequestNotes,
    ReviewRequestNotes,
    CredentialReplayEvidence,
    ErasureRefusalDetails,
}

impl From<CliRetentionCategory> for temper_core::types::erasure::RetentionCategory {
    fn from(c: CliRetentionCategory) -> Self {
        use temper_core::types::erasure::RetentionCategory;
        match c {
            CliRetentionCategory::StandingReasons => RetentionCategory::StandingReasons,
            CliRetentionCategory::GovernanceReasons => RetentionCategory::GovernanceReasons,
            CliRetentionCategory::JoinRequestNotes => RetentionCategory::JoinRequestNotes,
            CliRetentionCategory::ReviewRequestNotes => RetentionCategory::ReviewRequestNotes,
            CliRetentionCategory::CredentialReplayEvidence => {
                RetentionCategory::CredentialReplayEvidence
            }
            CliRetentionCategory::ErasureRefusalDetails => RetentionCategory::ErasureRefusalDetails,
        }
    }
}

/// Per-act agent-authorship + invocation-correlation flags shared by every authored-write CLI
/// command (resource create, edge assert/fold) via `#[command(flatten)]`. All optional and
/// available to any caller — agent-driven CLI is the *expected* case, not a restricted one.
/// `confidence` is required iff any other authorship flag is set (enforced by
/// [`temper_core::types::ActInput::into_act_context`] at the consuming surface).
#[derive(clap::Args, Debug, Clone, Default)]
pub struct ActArgs {
    /// Correlate this act with an open invocation envelope (its ref/UUID from `invocation open`).
    #[arg(long)]
    pub invocation: Option<String>,
    /// Stitch this write into an act-grain thread shared with other writes (a bare UUID you mint).
    /// Provenance only — it never authorizes. Omit and the event self-roots.
    #[arg(long)]
    pub correlation: Option<String>,
    /// Graded authorship confidence: tentative, probable, or confident.
    #[arg(long, value_enum)]
    pub confidence: Option<CliConfidence>,
    /// Free-text reasoning for the act (authorship; requires --confidence).
    #[arg(long)]
    pub reasoning: Option<String>,
    /// Structured rationale for the act (authorship; requires --confidence).
    #[arg(long)]
    pub rationale: Option<String>,
    /// Persona/role the author acted as (authorship; requires --confidence).
    #[arg(long)]
    pub persona: Option<String>,
    /// Model that authored the act (authorship; requires --confidence).
    #[arg(long)]
    pub model: Option<String>,
}

/// Meta expectations for a conditional write: `resource meta set` and `resource update`.
///
/// The write lands only if every expectation holds now, judged by the server under the resource's
/// writer lock; otherwise nothing is written and the command fails with `PRECONDITION_FAILED`.
#[derive(clap::Args, Debug, Clone, Default)]
pub struct ExpectArgs {
    /// Write only if these meta values hold now, as a JSON object:
    /// '{"open":{"KEY":VALUE},"managed":{"temper-KEY":VALUE}}'. A top-level null means
    /// absent, and a key need not be one this write sets. If any does not hold, nothing is written,
    /// the exit code is 1, and `--format json` prints code PRECONDITION_FAILED with each failed key
    /// and its current value in `details.failed`. Guard on a value unique to you: a current value
    /// equal to your own means an earlier attempt of yours landed.
    #[arg(long, value_name = "JSON")]
    pub expect: Option<String>,
    /// Write only if this key is absent now: `open:<key>` or `managed:<key>`. Repeatable, and
    /// combined with --expect; the same as naming the key with null there. A misspelled key reads
    /// as absent, so its guard always holds.
    #[arg(long, value_name = "TIER:KEY")]
    pub expect_absent: Vec<String>,
}

impl ExpectArgs {
    /// The flags as the wire's `expect`, or `None` when neither was given (an unconditional write,
    /// exactly as before). Only the flags' own shape is checked here; which keys a tier may name is
    /// the server's rule, refused there with a `400`.
    pub fn into_meta_expect(
        self,
    ) -> Result<Option<temper_core::types::precondition::MetaExpect>, temper_core::error::TemperError>
    {
        use temper_core::error::TemperError;
        if self.expect.is_none() && self.expect_absent.is_empty() {
            return Ok(None);
        }
        let mut expect: temper_core::types::precondition::MetaExpect = match self.expect.as_deref()
        {
            Some(raw) => serde_json::from_str(raw).map_err(|e| {
                TemperError::BadRequest(format!(
                    "--expect is not a meta expectation (an object with optional `open` and \
                     `managed` objects; any other member is refused): {e}"
                ))
            })?,
            None => Default::default(),
        };
        for flag in &self.expect_absent {
            let (tier, key) = match flag.split_once(':') {
                Some(("open", key)) => (&mut expect.open, key),
                Some(("managed", key)) => (&mut expect.managed, key),
                _ => {
                    return Err(TemperError::BadRequest(format!(
                        "--expect-absent {flag:?} is not `open:<key>` or `managed:<key>`"
                    )))
                }
            };
            if key.is_empty() {
                return Err(TemperError::BadRequest(format!(
                    "--expect-absent {flag:?} names no key"
                )));
            }
            match tier.get(key) {
                Some(value) if !value.is_null() => {
                    return Err(TemperError::BadRequest(format!(
                        "--expect-absent {flag:?} contradicts --expect, which expects a value \
                         for that key"
                    )))
                }
                _ => {
                    tier.insert(key.to_string(), serde_json::Value::Null);
                }
            }
        }
        Ok(Some(expect))
    }
}

impl ActArgs {
    /// Parse the flags into the shared [`temper_core::types::ActInput`] wire shape. The invocation
    /// ref resolves trailing-UUID-only (like every other ref). The
    /// confidence-required-iff-authorship rule is enforced downstream by `into_act_context`.
    pub fn into_act_input(
        self,
    ) -> Result<temper_core::types::ActInput, temper_core::error::TemperError> {
        let invocation_id = self
            .invocation
            .as_deref()
            .map(|r| {
                temper_workflow::operations::parse_ref(r)
                    .map(|id| temper_core::types::ids::InvocationId::from(id.0))
            })
            .transpose()?;
        let correlation_id = self
            .correlation
            .as_deref()
            .map(|r| {
                temper_workflow::operations::parse_ref(r)
                    .map(|id| temper_core::types::ids::CorrelationId::from(id.0))
            })
            .transpose()?;
        Ok(temper_core::types::ActInput {
            invocation_id,
            correlation_id,
            reasoning: self.reasoning,
            confidence: self.confidence.map(Into::into),
            rationale: self.rationale,
            persona: self.persona,
            model: self.model,
        })
    }
}

#[derive(Parser)]
#[command(
    name = "temper",
    version = env!("CARGO_PKG_VERSION"),
    about = "Developer workflow tool for agent-assisted development",
    styles = crate::output::clap_styles()
)]
pub struct Cli {
    /// Path to vault (overrides TEMPER_VAULT and auto-detection)
    #[arg(long, global = true)]
    pub vault: Option<String>,

    /// Output format: json | toon (default: toon on a TTY, json otherwise).
    /// Precedence: --format → TEMPER_FORMAT → cli.format config → TTY default.
    #[arg(long, global = true)]
    pub format: Option<String>,

    /// ONNX intra-op threads for embedding. `0` = let ONNX Runtime decide.
    /// Default: this machine's performance-core count (NOT its total core count —
    /// efficiency cores measurably slow the batch down).
    /// Precedence: --embed-threads → TEMPER_ONNX_INTRA_THREADS → detected → 1.
    #[arg(long, global = true, value_name = "N")]
    pub embed_threads: Option<usize>,

    /// Color output: auto | always | never (default: auto).
    /// Precedence: --color → TEMPER_COLOR → cli.color config → NO_COLOR → auto.
    #[arg(long, global = true)]
    pub color: Option<String>,

    #[command(subcommand)]
    pub command: Commands,
}

#[derive(Subcommand)]
// clap command enums are parsed once per process at startup and never stored in
// bulk or moved on a hot path, so the variant-size disparity has no runtime cost.
// Boxing individual CLI arg fields (clippy's suggestion) hurts derive ergonomics
// and readability for no benefit.
#[expect(
    clippy::large_enum_variant,
    reason = "clap arg-definition enum, parsed once"
)]
pub enum Commands {
    /// Initialize a new vault
    Init {
        /// Path for the new vault (default: current directory)
        path: Option<String>,
        /// Skip interactive prompts
        #[arg(long)]
        no_interactive: bool,
        /// Self-host: instance base URL (e.g. <https://temper.acme.com>)
        ///
        /// For Auth0/Okta this requires `--auth-domain`, `--auth-client-id`, and
        /// `--auth-audience` (validated at run time); `--idp temper-as` needs only this flag.
        #[arg(long)]
        instance_url: Option<String>,
        /// Self-host: OAuth provider domain (e.g. acme.us.auth0.com or acme.okta.com)
        #[arg(long)]
        auth_domain: Option<String>,
        /// Self-host: CLI application client_id
        #[arg(long)]
        auth_client_id: Option<String>,
        /// Self-host: API audience (e.g. <https://temper.acme.com/api>)
        #[arg(long)]
        auth_audience: Option<String>,
        /// Self-host: identity provider URL shape (default: auth0)
        #[arg(long, default_value = "auth0")]
        idp: String,
        /// Self-host: Okta authorization server ID (required with --idp okta)
        #[arg(long)]
        auth_server_id: Option<String>,
    },
    /// Check vault integrity and tool health
    Check {
        #[arg(long)]
        quiet: bool,
    },
    /// Show vault status overview
    Status {
        #[arg(long)]
        verbose: bool,
    },
    /// Manage resources (tasks, goals, sessions, research, concepts, decisions)
    Resource {
        #[command(subcommand)]
        action: ResourceAction,
    },
    /// List and show data artifacts owned by a resource
    DataArtifact {
        #[command(subcommand)]
        action: DataArtifactAction,
    },
    /// Manage contexts (projects)
    Context {
        #[command(subcommand)]
        action: ContextAction,
    },
    /// Context primer for new sessions — active goals, in-progress tasks, recent session pointers, and what is pending for you
    Warmup {
        /// Context ref (`@owner/slug` or UUID). Required — no context name is
        /// guaranteed to exist for a given principal, so there is no safe default.
        #[arg(long)]
        context: String,
        /// How many recent sessions to surface. Precedence: --sessions → cli.warmup_sessions config → 5
        #[arg(long)]
        sessions: Option<usize>,
        /// How many active goals to list. Precedence: --goals → cli.warmup_goals config → 20
        #[arg(long)]
        goals: Option<usize>,
    },
    /// List the pending team invitations addressed to you
    Invitations,
    /// Manage agent skill (install for Claude Code or opencode)
    Skill {
        #[command(subcommand)]
        action: SkillAction,
    },
    /// Manage the memory index projected from Temper
    Memory {
        #[command(subcommand)]
        action: MemoryAction,
    },
    /// Authenticate with temper cloud
    #[command(name = "auth")]
    Auth {
        #[command(subcommand)]
        action: AuthAction,
    },

    /// Manage the Slack account link
    Slack {
        #[command(subcommand)]
        action: SlackAction,
    },

    /// Manage team membership and access
    Team {
        #[command(subcommand)]
        action: TeamAction,
    },

    /// Administer the deployment — system settings, principals, machine clients, connections, and subscriptions
    Admin {
        #[command(subcommand)]
        action: AdminAction,
    },

    /// Materialize a context's resources into the local read-only projection
    Pull {
        /// Context name to pull
        context: String,
    },

    /// Manage temper global config
    Config {
        #[command(subcommand)]
        action: ConfigAction,
    },

    /// Run a composed query — declared acts, piped, answered in one round trip
    ///
    /// The plan is JSON. Source it like a resource body: `--plan @<path>` wins, `--plan -` always
    /// reads stdin, and a piped stdin is auto-detected. Unlike `resource update` there is no
    /// frontmatter-only case, so a missing plan is an error.
    Query {
        /// Plan source: `@<path>` to read a file, `-` to read stdin. Omit to auto-detect a pipe.
        #[arg(long)]
        plan: Option<String>,
        /// Check the plan's shape locally and exit — no network, no token, no server consulted.
        ///
        /// Reports EXPRESSIBILITY: whether the plan is well-formed against the published contract.
        /// A clean result does not promise the server will run it; only the server knows what it
        /// has built. Refusals print to stdout as data and the exit code is non-zero.
        ///
        /// Also reports CAPABILITY FINDINGS: what this client's build would refuse beyond the
        /// shape, with the server's own reasons. They are only as current as this client, are not
        /// refusals, and leave the exit code zero unless `--strict` is given.
        #[arg(long)]
        check: bool,
        /// With `--check`: fail (exit non-zero) on capability findings too. For a caller that
        /// knows this client matches the server it will send the plan to.
        #[arg(long, requires = "check")]
        strict: bool,
    },

    /// Search the knowledge base
    Search {
        /// Search query text
        query: String,
        /// Filter by context ref (UUID or @owner/slug, e.g. @me/temper or +team/general)
        #[arg(long)]
        context: Option<String>,
        /// Scope search to a cognitive map (UUID or decorated ref). Mutually exclusive with
        /// --context. Search scopes to ONE anchor; asking several maps at once is a composition.
        #[arg(long = "cogmap")]
        cogmap: Vec<String>,
        /// Filter by document type
        #[arg(long)]
        doc_type: Option<String>,
        /// Maximum results (default 10)
        #[arg(long)]
        limit: Option<i64>,
        /// Skip this many results. Applied per arm — the exact and wide arms page
        /// independently, because their quantities are incommensurable.
        #[arg(long)]
        offset: Option<i64>,
        /// Narrow to specific resources, by ref (UUID or decorated `slug-<uuid>`). Repeatable.
        /// Composes with --context / --cogmap rather than replacing them.
        #[arg(long = "within")]
        within: Vec<String>,
        /// Use text-only search (no local embedding needed). The wide arm has no signal to run
        /// on without an embedding and will say so rather than returning an empty list.
        #[arg(long)]
        text_only: bool,
    },

    /// Assert or mutate a relationship between resources (writes go through the cloud API)
    Edge {
        #[command(subcommand)]
        action: EdgeAction,
    },

    /// Commit, read, list, and relate binary blobs (writes go through the cloud API)
    Blob {
        #[command(subcommand)]
        action: BlobAction,
    },

    /// Operate on cognitive maps (create, read, reconcile, materialize, bind, grant)
    Cogmap {
        #[command(subcommand)]
        cmd: CogmapCmd,
    },

    /// Operate on agent-invocation envelopes (open / close / show / list)
    Invocation {
        #[command(subcommand)]
        cmd: InvocationCmd,
    },

    /// Team-self-cognition steward ingest trigger (delta / advance-watermark)
    Steward {
        #[command(subcommand)]
        cmd: StewardCmd,
    },

    /// Auditor worker doors: claim citation-audit jobs, complete them, survey coverage
    Auditor {
        #[command(subcommand)]
        cmd: AuditorCmd,
    },

    /// Your profile: show it, or update its display name and preferences
    Profile {
        #[command(subcommand)]
        action: ProfileAction,
    },

    /// Ask the service whether it is up: its status, version, and build commit. Needs no login.
    ///
    /// Wraps `GET /api/health`.
    Health,

    /// Walk the knowledge graph — orient with no question, or move from where you are.
    ///
    /// The CLI peer of the web graph surface's two reads. Both are access-gated: you see
    /// your own reach and nothing beyond it.
    Graph {
        #[command(subcommand)]
        cmd: GraphCmd,
    },

    /// Read the event trail (append-only history) of a graph element — a resource
    /// node or a relationship edge.
    ///
    /// Wraps the same access-gated ledger read the web UI's trail rail uses
    /// (`GET /api/graph/elements/{kind}/{id}/trail`): a time-ordered list of the
    /// events that produced and mutated the element, each with its actor, timestamp,
    /// confidence, and replay-sufficient payload. An element you cannot read (or that
    /// does not exist) yields an empty trail, never an error. For the newest position of
    /// many elements in one call, use `temper graph positions`.
    ///
    /// A resource's trail holds the events that name the resource itself, so its last
    /// event id and its event count move only on: the resource's create, update,
    /// finalize, reblock, move, reassignment and delete (`resource_created`,
    /// `resource_updated`, `resource_finalized`, `resource_reblocked`,
    /// `resource_rehomed`, `resource_departed`, `resource_reassigned`,
    /// `resource_deleted`); a write to one of its content blocks (`block_created`,
    /// `block_mutated`, `block_provenance_annotated`, `citation_audited`); a property
    /// write on it, an `open_meta` or managed key set or cleared (`property_set`,
    /// `property_unset`) or a facet set (`property_asserted`); and a data artifact
    /// committed on it (`data_artifact_committed`).
    ///
    /// An edge is its own element. Asserting, retyping, reweighting or retracting an
    /// edge, or setting or retracting one of its facets (`property_retracted`), moves
    /// the edge's trail (`temper trail edge <id>`) and leaves the trails of the
    /// resources it connects unchanged.
    ///
    /// Blob, context, shape and cognitive-map events, administrative events and
    /// received webhooks are on no resource's trail. So a cognitive map's charter
    /// resource, which cognitive-map events create and rewrite, shows neither act on
    /// its trail. Of the administrative acts, only a field scrub moves a resource's
    /// trail: it clears the field with the ordinary `resource_updated`, `property_set`
    /// and `property_unset` events.
    Trail {
        /// Which element to trail: `node` (a resource) or `edge` (a relationship).
        kind: CliElementKind,
        /// The element, by ref: a resource ref (UUID or decorated `slug-<uuid>`) for a
        /// node, or the edge's UUID for an edge. Only the trailing UUID is used.
        r#ref: String,
    },

    /// Print the CLI version, optionally with the running binary's SHA-256 or
    /// an offline (or online) manifest verdict.
    ///
    /// `temper --version` / `-V` (injected by clap) is the terse form. This
    /// subcommand renders a typed report through the `--format json|toon`
    /// machinery; `--checksum` folds in the running binary's own SHA-256 and
    /// resolved path (self-attestation — NOT the published archive checksum).
    Version {
        /// Also compute and print the SHA-256 of the running binary.
        #[arg(long)]
        checksum: bool,

        /// Verify the installed files against the release manifest beside
        /// them. Offline: detects corruption and drift, not an attacker who
        /// could replace both the binary and the manifest.
        #[arg(long)]
        verify: bool,

        /// Re-fetch the published manifest for this version and host triple
        /// from GitHub, and compare against that instead of the copy
        /// installed beside the binary. Once the manifest agrees, also
        /// verifies GitHub's build-provenance attestation for the published
        /// archive against a pinned Sigstore trust root — the same check
        /// `temper update` performs before installing. Requires --verify.
        #[arg(long, requires = "verify")]
        online: bool,
    },

    /// Self-update the CLI to the latest release (curl-script installs only).
    ///
    /// Resolves the latest published release and compares it against the
    /// running binary's compiled version. When newer (or with `--force`),
    /// downloads that release's archive and manifest, verifies GitHub's
    /// build-provenance attestation for that exact downloaded archive against
    /// a pinned Sigstore trust root (mandatory — there is no bypass flag),
    /// verifies every manifest file against the same archive's contents, and
    /// only then hands the already-verified archive to the embedded installer
    /// to atomically replace the whole install directory (binary + bundled
    /// `lib/libonnxruntime.*`), re-pointing the on-PATH symlink. Refuses on
    /// `cargo install` builds (no archive provenance). `--check` reports
    /// current-vs-latest, mutating nothing. Unix-first; Windows self-update
    /// is a follow-up.
    Update {
        /// Report current-vs-latest and exit without mutating anything (dry run).
        #[arg(long)]
        check: bool,
        /// Pin a specific release tag to install (e.g. v0.3.0), bypassing the
        /// latest-release lookup and the already-current no-op.
        #[arg(long)]
        version: Option<String>,
        /// Reinstall even when already on the latest version (repair path).
        #[arg(long)]
        force: bool,
    },
}

#[derive(Subcommand)]
#[expect(
    clippy::large_enum_variant,
    reason = "clap arg-definition enum, parsed once"
)]
pub enum ResourceAction {
    /// Create a new resource
    Create {
        /// Resource type (task, goal, session, research, concept, decision)
        #[arg(long)]
        r#type: String,
        /// Resource title
        #[arg(long)]
        title: Option<String>,
        /// Context ref (UUID or @owner/slug, e.g. @me/temper or +team/general).
        /// Mutually exclusive with --cogmap; specify exactly one home.
        #[arg(long)]
        context: Option<String>,
        /// Cognitive-map ref (UUID or decorated `slug-<uuid>`) to home the
        /// resource in. Mutually exclusive with --context; specify exactly one.
        #[arg(long)]
        cogmap: Option<String>,
        /// Work mode: plan or build (task only)
        #[arg(long)]
        mode: Option<String>,
        /// Work effort: small, medium, large (task only)
        #[arg(long)]
        effort: Option<String>,
        /// Open (caller-defined) frontmatter as a JSON object string, e.g.
        /// --open-meta '{"marker":"x","reviewed":true}'. These are the free-form
        /// "bring-your-own" fields; the closed temper-* vocabulary uses the typed
        /// flags (--mode/--effort/…). Must be a JSON object; a null value is
        /// refused on create (null deletes a key on update — omit the key here).
        #[arg(long)]
        open_meta: Option<String>,
        /// Link this resource to a goal by ref (UUID or decorated `slug-<uuid>`).
        /// Projects a live `advances`→goal edge from the new resource on create.
        #[arg(long)]
        goal: Option<String>,
        /// Link this session to a task (session only): its ref, bare UUID, title slug,
        /// unambiguous slug suffix or seq number. Asserts a session→task `advances`
        /// relationship after creation; the JSON's `task_link.status` says whether it landed.
        #[arg(long)]
        task: Option<String>,
        /// Print the raw template and exit
        #[arg(long)]
        show_template: bool,
        #[arg(long, hide = true)]
        stdin: bool,
        /// Body content: '@PATH' reads a file, '-' reads stdin, or omit to
        /// use piped stdin implicitly.
        #[arg(long)]
        body: Option<String>,
        /// Source path or http(s) URL — extract markdown via temper-ingest and use as body.
        /// Supported formats: md/markdown, txt/text, html/htm, pdf (text-layer PDFs only —
        /// a scanned or image-only PDF extracts nothing, as there is no OCR). Mutually
        /// exclusive with --body. http(s) URLs are fetched; a local file may be given as a
        /// plain path or a file:// URI.
        #[arg(long, conflicts_with = "body")]
        from: Option<String>,
        /// Provenance sources this body was distilled from — comma-separated resource
        /// refs (UUID or decorated) and/or external http/https URLs. Each becomes a
        /// block-provenance record on the resource's body block (URLs via the 'remote' kind).
        #[arg(long, value_delimiter = ',')]
        sources: Vec<String>,
        /// Also assert a `derived_from` edge from the new resource to each
        /// resource-valued `--sources` entry. Remote URLs are skipped (no edge target).
        ///
        /// Not atomic: the edges are asserted after the create commits. A failed edge
        /// warns rather than failing the command — `edge assert` is idempotent, so
        /// re-asserting is safe, while re-running a create is safe only with the
        /// `--idempotency-key` it was first sent with.
        #[arg(long, requires = "sources")]
        sources_as_edges: bool,
        /// Suppress the `--from <url>` provenance default. By default a URL `--from` sets the
        /// resource's origin and seeds a Remote block-provenance record from it (so `create
        /// --from <url>` is citation-grade with no extra flags); `--no-source` opts out, leaving
        /// the origin empty and recording no provenance. Mutually exclusive with `--sources`.
        #[arg(long, conflicts_with = "sources")]
        no_source: bool,
        /// Preserve the original as a blob (`derivation-source-preservable`, D3): with a LOCAL
        /// file `--from`, the file's raw bytes are committed as a blob homed in the same
        /// context/cogmap, and a `derivation_source` edge is asserted from the resource to the
        /// blob — the provenance question later is a graph read (`blob relations`/`blob get`).
        /// Not atomic: blob + edge assert after the create commits, warnings rather than
        /// failures (re-running is safe on the blob; the create is re-runnable only with
        /// its first `--idempotency-key`).
        #[arg(long, requires = "from")]
        preserve_source: bool,
        /// Make a retried create safe: re-issuing a create with the same key returns the resource
        /// the first one created, and never creates a second. Mint one UUID per resource you mean
        /// to create, before the first attempt, and send it on every retry of that create. Keys
        /// are scoped to you; a replay returns the first write as it stands and does not compare
        /// bodies, so a key reused for a different resource returns the old one. Omitted: the
        /// CLI mints one, and a network error prints it so the retry can reuse it.
        #[arg(long, value_name = "UUID", conflicts_with = "show_template")]
        idempotency_key: Option<uuid::Uuid>,
        /// The key `main` minted for a create given no `--idempotency-key`
        /// (`reconcile_hint::pin_create_idempotency_key`). Never parsed: kept apart from the
        /// caller's key because a key the caller chose is a promise the create must keep, and a
        /// minted one is not.
        #[arg(skip)]
        minted_idempotency_key: Option<uuid::Uuid>,
        /// Per-act authorship + invocation-correlation flags.
        #[command(flatten)]
        act: ActArgs,
    },
    /// List resources, optionally of a given type
    List {
        /// Resource type (task, goal, session, research, concept, decision).
        /// Optional — omit to list across every doc type, which is what makes a
        /// cross-type axis like `--tag` answerable in one call.
        #[arg(long)]
        r#type: Option<String>,
        /// Filter by tag (repeatable). `--tag a --tag b` returns resources carrying
        /// BOTH — each added tag narrows. Matching is exact and case-insensitive.
        /// Not doc-type-scoped: tags span every doc type, so this composes with
        /// `--type` or stands alone.
        #[arg(long = "tag")]
        tag: Vec<String>,
        /// Filter by context ref (UUID or @owner/slug, e.g. @me/temper or +team/general)
        #[arg(long)]
        context: Option<String>,
        /// Scope to resources homed in one or more cognitive maps (UUID or decorated ref).
        /// Repeatable — `--cogmap A --cogmap B` lists resources homed in either. Mutually
        /// exclusive with --context.
        #[arg(long = "cogmap")]
        cogmap: Vec<String>,
        /// List these resources by id (UUID or decorated ref; comma-separated or repeated),
        /// at most 256. Returns the ones you can see and nothing else: an id that does not
        /// exist, is deleted, is not visible to you, or is an unfinished upload is simply
        /// absent from the rows. Raises the page size to at least the number of ids.
        #[arg(long = "ids", value_delimiter = ',')]
        ids: Vec<String>,
        /// Page size (default 20). A DEFAULT, not a cap: whatever you pass is honoured
        /// unchanged, and there is no server-side clamp. The response always carries
        /// `total` (the full match count), `returned`, and `truncated`, so a capped page
        /// is self-evident. Conflicts with --all.
        #[arg(long, conflicts_with = "all")]
        limit: Option<usize>,
        /// Return ALL matching results (no page cap). Reach for this before
        /// asserting a set is complete or a resource is absent. Conflicts with --limit.
        #[arg(long)]
        all: bool,
        /// Skip the first N matching results (pagination). Conflicts with --page,
        /// which is the same axis counted in pages instead of rows.
        #[arg(long, conflicts_with = "page")]
        offset: Option<usize>,
        /// Page number, 1-indexed — `--page 1` is the first page. Resolves to
        /// `(page - 1) * <effective limit>`, so it counts in whatever `--limit` is in
        /// force (`--page 3 --limit 5` starts at row 10, not 40). Conflicts with
        /// --offset (the same axis in rows) and with --all (an uncapped page has no
        /// page number).
        #[arg(long, conflicts_with_all = ["offset", "all"],
              value_parser = clap::builder::RangedU64ValueParser::<usize>::new().range(1..))]
        page: Option<usize>,
        /// Sort as `<field>[:asc|desc]`. Fields: updated, created, title, stage,
        /// seq, context, doctype. Direction defaults per field (time/seq → desc,
        /// text → asc). Omit for the default `updated:desc`.
        #[arg(long)]
        sort: Option<String>,
        /// Filter to titles containing this substring (case-insensitive). A cheap
        /// way to narrow a large set instead of paging blind.
        #[arg(long)]
        title_contains: Option<String>,
        /// Filter by stage (task only)
        #[arg(long)]
        stage: Option<String>,
        /// Filter to resources advancing this goal (any type: its tasks, decisions,
        /// evidence)
        #[arg(long)]
        goal: Option<String>,
        /// Filter by status (goal only)
        #[arg(long)]
        status: Option<String>,
        /// Add a section to every row (comma-separated or repeated). `--with open-meta`
        /// fills the open metadata tier — the same envelope and the same row type as the
        /// default list, since asking for a section adds a part to the one shape rather
        /// than selecting a second one. The managed tier is always present either way.
        /// `body` is deliberately not offered here: a page of reconstructed bodies is an
        /// unbounded payload behind a flag that reads as cheap — use `show` per row.
        #[arg(long = "with", value_delimiter = ',',
              value_parser = crate::commands::resource_sections::list_section_parser())]
        with: Vec<String>,
        /// Drop a section from every row (comma-separated or repeated). `list` asks for
        /// none by default, so this is only meaningful against a `--with` on the same
        /// invocation — and naming one section in both is a hard error, not a precedence
        /// rule.
        #[arg(long = "without", value_delimiter = ',',
              value_parser = crate::commands::resource_sections::list_section_parser())]
        without: Vec<String>,
        /// Subselect top-level response keys on each row (anchor key
        /// always preserved). Use jq for nested projection.
        #[arg(long, value_delimiter = ',')]
        fields: Vec<String>,
    },
    /// Describe the recognized open_meta conventions (the self-describing schema)
    ///
    /// Prints the recognized open (caller-defined) frontmatter keys, their shapes, and — via each
    /// key's description — whether it is FTS-indexed (and at what weight) or shape-only, plus the
    /// discouraged bare keys. The open tier stays free-form; this is guidance, not a closed
    /// vocabulary. Mirrors the MCP `describe_open_meta` tool.
    ///
    /// Asks the server (`GET /api/schema/open-meta`): the deployment you write to is the one that
    /// validates, and its schema can differ from this binary's when the two versions do. `--local`
    /// answers offline from the schema compiled into this binary.
    DescribeOpenMeta {
        /// Answer from the schema compiled into this binary instead of asking the server
        #[arg(long)]
        local: bool,
    },
    /// List the document types, with whether each has a schema and its required fields.
    ///
    /// Asks the server (`GET /api/schema/doc-types`); `--local` answers offline from this binary.
    DocTypes {
        /// Answer from the schema compiled into this binary instead of asking the server
        #[arg(long)]
        local: bool,
    },
    /// Describe one document type: its JSON Schema, required fields, closed vocabularies (a
    /// task's stages, a goal's statuses), and an example managed tier.
    ///
    /// Asks the server (`GET /api/schema/doc-types/{name}`); `--local` answers offline from this
    /// binary.
    DescribeType {
        /// The document type, e.g. `task`
        name: String,
        /// Answer from the schema compiled into this binary instead of asking the server
        #[arg(long)]
        local: bool,
    },
    /// List a resource's connections: its edges in both directions, one page.
    ///
    /// Wraps `GET /api/resources/{id}/connections`; the answer says whether rows were left out.
    Connections {
        /// Resource ref: a UUID or the decorated `slug-<uuid>` form
        r#ref: String,
        /// Max connections (the service defaults to 50 and clamps to 1..=200)
        #[arg(long)]
        limit: Option<i32>,
        /// Continue after this position: the `next` of the previous page, unchanged
        #[arg(long)]
        after: Option<String>,
    },
    /// List the signed audit verdicts recorded against a finding's citations.
    ///
    /// Wraps `GET /api/resources/{id}/citation-audits`. Record one with `audit-citation`.
    CitationAudits {
        /// The finding's ref: a UUID or the decorated `slug-<uuid>` form
        r#ref: String,
    },
    /// Show a resource's content
    ///
    /// Output formats. `--format json` returns one document whose `content` key is
    /// `GET /api/resources/{id}/content`'s markdown unchanged (`--fields content` keeps the
    /// envelope and `id`), so `content` is byte-exact when `body_storage` is `verbatim`. `toon`
    /// (the default on a terminal) prints the frontmatter, then `---\n`, then the body plus one
    /// extra trailing `\n`: it is not byte-exact, so never hash or diff it.
    Show {
        /// Resource ref: a UUID or the decorated `slug-<uuid>` form
        r#ref: String,
        /// Show graph edges connected to this resource
        #[arg(long)]
        edges: bool,
        /// Show the resource's derived_from lineage — what it derives from
        /// (ancestors) and what derives from it (descendants), access-gated.
        /// Calls GET /lineage.
        #[arg(long)]
        lineage: bool,
        /// Show itemized per-block provenance — the sources each of the
        /// resource's content blocks was distilled from. Calls GET /provenance.
        #[arg(long)]
        provenance: bool,
        /// Add a section (comma-separated or repeated). `show` already carries `body` and
        /// `open-meta`; `--with edges` folds this resource's graph edges into the same
        /// document (the long form of `--edges`).
        ///
        /// The peer is polymorphic (the 2026-09-02 S6 deferral, landed): resource peers
        /// carry their title; blob peers — the `derivation_source` edge
        /// `--preserve-source` asserts, say — are addressed by bare id alone, so this
        /// section answers "what is this resource derived from" from the
        /// resource side. `temper blob relations <blob-id>` remains the blob-side view.
        /// Cogmap-ended edges are not rendered here, and the walk surfaces stay
        /// node-typed: an edge listing may render a blob, a walk never materializes one.
        #[arg(long = "with", value_delimiter = ',',
              value_parser = crate::commands::resource_sections::show_section_parser())]
        with: Vec<String>,
        /// Drop a section (comma-separated or repeated). `--without body` is the cheap
        /// orientation read: everything `show` returns except the reconstructed markdown,
        /// and it composes freely with `--with edges`. Naming one section in both `--with`
        /// and `--without` is a hard error, not a precedence rule.
        #[arg(long = "without", value_delimiter = ',',
              value_parser = crate::commands::resource_sections::show_section_parser())]
        without: Vec<String>,
        /// Subselect top-level response keys (the anchor key `id` is always
        /// preserved). Use jq for nested projection.
        #[arg(long, value_delimiter = ',')]
        fields: Vec<String>,
    },
    /// Show a resource's evidential-standing shape — the maturity vector
    /// (independence-discounted breadth, adversarial survival, contradiction
    /// balance, freshness) plus a lossy read-time `band` chip carried WITH the
    /// shape, never in place of it. Calls GET /evidence.
    Evidence {
        /// Resource ref: a UUID or the decorated `slug-<uuid>` form
        r#ref: String,
    },
    /// Read one content block by address — the three-state resolution
    ///
    /// States `live`, `folded`, or `absent` BY NAME in the envelope's `state` field.
    /// `live` carries the block's identity, its chunks' identities (structure and
    /// hashes, never prose), and its provenance rows. `folded` means a re-partition
    /// folded it away; the envelope carries the persisted attribution history plus a
    /// `disposition` stating where the content went — `located` names the absorber and
    /// carried successor blocks (only those you can read, each with its
    /// `home_resource_id`), `content_gone`, or `unrecorded` (the ledger does not carry
    /// the mapping). Address a folded successor by its own composed address
    /// `<home>#<block-uuid>`. `absent` — a block that does not exist or is not visible
    /// to you, indistinguishable by design — exits non-zero.
    /// Calls GET /resources/{id}/blocks/{block_id}.
    ReadBlock {
        /// Resource ref: a UUID, the decorated `slug-<uuid>` form, or the composed block
        /// address `<resource>#<block-uuid>`
        r#ref: String,
        /// The content block UUID. Omit when the ref carries the composed form
        /// `<resource>#<block-uuid>`
        block_id: Option<String>,
    },
    /// Update a resource's frontmatter and/or body
    ///
    /// Mutates frontmatter from flag args. Optionally rewrites the body — the
    /// body trio (content + content_hash + chunks_packed) is PATCHed alongside
    /// any frontmatter changes in a single API call.
    ///
    /// Body-source precedence, first match wins:
    ///
    /// 1. `--body @<path>` — read the file; stdin is ignored entirely.
    /// 2. `--body -` — read stdin explicitly (blocks; errors on a TTY or empty input).
    /// 3. implicit stdin — read stdin only when it is a non-TTY with input *ready* and non-empty (the `cat new.md | temper resource update <ref>` case); an idle or empty pipe is "no body".
    /// 4. none of the above — the body is left unchanged; only frontmatter is PATCHed.
    ///
    /// `--body-append` takes the same `@<path>` and `-`, adds to the body instead of rewriting it,
    /// and never reads implicit stdin.
    ///
    /// FOOTGUN: implicit non-TTY stdin is a body rewrite. Do NOT run `update`
    /// inside a redirected loop (`while read n ref; do temper resource update
    /// "$ref" --title …; done < refs.txt`): every `update` inherits the loop's
    /// stdin (`refs.txt`) and rewrites the body with the leftover lines. For
    /// frontmatter-only edits (e.g. `--title`), invoke once per resource with
    /// stdin untouched; rewrite a body only via an explicit `cat file | temper
    /// resource update <ref>`.
    Update {
        /// Resource ref: a UUID or the decorated `slug-<uuid>` form
        r#ref: String,
        /// New resource type (converts the resource)
        #[arg(long)]
        type_to: Option<String>,
        /// Move resource to a new context
        #[arg(long)]
        context_to: Option<String>,
        // --- Base schema fields ---
        /// Update title
        #[arg(long)]
        title: Option<String>,
        /// Add tag, keeping existing ones (repeatable). To replace or clear the
        /// list instead, use --open-meta '{"tags":[...]}' (or [] to clear).
        #[arg(long)]
        tags: Vec<String>,
        /// Add alias, keeping existing ones (repeatable)
        #[arg(long)]
        aliases: Vec<String>,
        /// Add relates-to reference, keeping existing ones (repeatable)
        #[arg(long)]
        relates_to: Vec<String>,
        /// Add reference, keeping existing ones (repeatable)
        #[arg(long)]
        references: Vec<String>,
        /// Add depends-on reference, keeping existing ones (repeatable)
        #[arg(long)]
        depends_on: Vec<String>,
        /// Add extends reference, keeping existing ones (repeatable)
        #[arg(long)]
        extends: Vec<String>,
        /// Add preceded-by reference, keeping existing ones (repeatable)
        #[arg(long)]
        preceded_by: Vec<String>,
        /// Add derived-from reference, keeping existing ones (repeatable)
        #[arg(long)]
        derived_from: Vec<String>,
        /// Open (caller-defined) frontmatter as a JSON object string, e.g.
        /// --open-meta '{"marker":"x","reviewed":true}'. REPLACES each key it
        /// names — including lists, so '{"tags":[]}' clears tags — and an
        /// explicit **null value DELETES the key**, e.g.
        /// --open-meta '{"word_count":null}' removes it (on create a null is
        /// refused: omit the key). The repeatable
        /// flags above ADD instead; when both name a key, this replace lands
        /// first and the additions union on top. Free-form "bring-your-own"
        /// fields; temper-* keys use the typed flags. Must be a JSON object.
        // `--open` is a hidden alias: `resource meta set` spells this tier that way, and a caller
        // moving between the two commands should not have to remember which is which.
        #[arg(long, alias = "open")]
        open_meta: Option<String>,
        /// Open (caller-defined) frontmatter to ADD, as a JSON object string of
        /// list-valued keys, e.g. --open-meta-add '{"reinforced":["2026-08-02"]}'.
        /// Mirrors --open-meta exactly but UNIONS each key over the stored list
        /// instead of replacing it, so accumulated history survives. This is the
        /// only way to add to a key the repeatable flags above do not name; every
        /// value must be a list (a scalar is refused rather than replacing the
        /// stored list). Where both this and a repeatable flag name one key, the
        /// two sets union.
        #[arg(long)]
        open_meta_add: Option<String>,
        // --- Managed (temper-*) fields: a closed vocabulary; caller-defined
        //     tags/relationships are open-tier (see --tags/--relates-to above) ---
        /// Task stage (backlog, in-progress, done, cancelled)
        #[arg(long)]
        stage: Option<String>,
        /// Task mode (plan, build)
        #[arg(long)]
        mode: Option<String>,
        /// Task effort (small, medium, large)
        #[arg(long)]
        effort: Option<String>,
        /// Task sequence number
        #[arg(long)]
        seq: Option<i64>,
        /// Git branch
        #[arg(long)]
        branch: Option<String>,
        /// Pull request URL
        #[arg(long)]
        pr: Option<String>,
        /// Set (or replace) the resource's goal by ref (UUID or decorated `slug-<uuid>`).
        /// Folds any existing `advances`→goal edge and asserts the new one. Conflicts
        /// with --clear-goal.
        #[arg(long, conflicts_with = "clear_goal")]
        goal: Option<String>,
        /// Clear the resource's goal — retract its `advances`→goal edge, leaving it
        /// goal-less. Conflicts with --goal.
        #[arg(long)]
        clear_goal: bool,
        // --- Goal-specific fields ---
        /// Goal status (active, completed, paused, cancelled)
        #[arg(long)]
        status: Option<String>,
        /// Body source, first match wins: `@<path>` reads a file (stdin ignored);
        /// `-` reads stdin explicitly (blocks; errors on a TTY or empty input);
        /// omit to auto-detect a *ready* non-TTY stdin pipe (an idle/empty pipe =
        /// no body). WARNING: implicit stdin is a body rewrite — never run this
        /// inside a `while read … done < file` loop (each call inherits the
        /// redirected file as its body); for frontmatter-only edits leave stdin
        /// untouched.
        #[arg(long)]
        body: Option<String>,
        /// Add text at the end of the body without reading or resending the body:
        /// `@<path>` reads a file, `-` reads stdin. The server adds it to the body as it
        /// stands when the write lands, so two appends at once both land. A line break goes
        /// in between when the body does not end in one; start the text with a blank line
        /// to begin a new paragraph. Piped stdin is ignored unless this is `-`. Refused while
        /// the body is still uploading, on a body saved before its exact text was kept (save it
        /// once with `--body`), and when it would leave a body of headings alone.
        #[arg(long, value_name = "SOURCE", conflicts_with_all = ["body", "content_block"])]
        body_append: Option<String>,
        /// Make a retried --body-append safe: mint one UUID per append, before the first
        /// attempt, and send it on every retry. The same command sent again with its key
        /// writes nothing; a different one under a used key is refused. Omitted: a retry
        /// after a lost answer may append twice. Keys are never removed while the resource
        /// exists; after its block history or a field of it is scrubbed, any repeat is refused.
        #[arg(long, value_name = "UUID", requires = "body_append")]
        idempotency_key: Option<uuid::Uuid>,
        /// Provenance sources this body was distilled from — comma-separated resource
        /// refs (UUID or decorated) or http(s) URLs. Each becomes a block-provenance
        /// record on the addressed block. Requires a body update.
        #[arg(long, value_delimiter = ',')]
        sources: Vec<String>,
        /// Which content block the body revise + `--sources` target (a block UUID). Omit to
        /// address the resource's sole body block (the default); required to revise a resource
        /// that has more than one block. The block must belong to the resource and be non-folded.
        #[arg(long)]
        content_block: Option<uuid::Uuid>,
        /// Meta expectations that make this update conditional.
        #[command(flatten)]
        expect: ExpectArgs,
        /// Write only if the resource's body is still exactly the bytes this token names: the
        /// `body_token` from `resource show --json`, or from an earlier `resource update --body`.
        /// If the body has changed, nothing is written, the exit code is 1, and `--format json`
        /// prints code PRECONDITION_FAILED with a `body` entry whose `current` is the body's
        /// token now: show the resource again and rebase. Guards the body only, never the title.
        #[arg(long, value_name = "TOKEN")]
        expect_body: Option<String>,
        /// Per-act authorship + invocation-correlation flags.
        #[command(flatten)]
        act: ActArgs,
    },
    /// Attach provenance sources to a resource's block — WITHOUT a body revise (issue #355).
    ///
    /// The annotate-only backfill: records block-provenance rows on the addressed block without
    /// re-chunking or re-embedding (body_hash and embeddings are unchanged), so a corpus imported
    /// without sources can be made citation-grade cheaply. Verify with `resource show --provenance`.
    ///
    /// Span locators ride the source URL verbatim via a URL-fragment convention — e.g.
    /// `--sources 'https://example.com/doc.md#L120-L180'` records the line range and surfaces it in
    /// `--provenance` output (no schema change; the fragment is preserved end-to-end).
    Annotate {
        /// Resource ref: a UUID or the decorated `slug-<uuid>` form
        r#ref: String,
        /// Provenance sources to attach — comma-separated resource refs (UUID or decorated) or
        /// http(s) URLs (optionally with a `#L<start>-L<end>` locator fragment). At least one
        /// required. Each becomes a block-provenance record on the addressed block.
        #[arg(long, value_delimiter = ',', required = true)]
        sources: Vec<String>,
        /// Which content block to annotate (a block UUID). Omit to address the resource's sole body
        /// block (the default); required for a resource that has more than one block. The block must
        /// belong to the resource and be non-folded.
        #[arg(long)]
        content_block: Option<uuid::Uuid>,
        /// Per-act authorship + invocation-correlation flags.
        #[command(flatten)]
        act: ActArgs,
    },
    /// Read or replace a resource's frontmatter without touching the body — the
    /// dedicated metadata-only door (`GET/PUT /api/resources/{id}/meta`).
    ///
    /// Distinct from `resource update`: that PATCHes frontmatter from typed flags and
    /// can carry a body revise; this door writes the tiers as JSON objects, the open tier and
    /// optionally the managed one, and merges per key.
    Meta {
        #[command(subcommand)]
        action: ResourceMetaAction,
    },
    /// Record a citation-audit verdict against one (block, source) citation — the
    /// block-addressed door (`POST /api/citation-audits`).
    ///
    /// The authorization subject is the finding that owns the block, resolved
    /// server-side — the caller never names a finding. Append-only: a later audit
    /// never erases an earlier one. Only Resource-kind sources are auditable; the
    /// value is the signed defensibility verdict in [-1.0, 1.0]. 404 collapses
    /// unreadable finding / unreadable cited source / self-audit / absent block into
    /// one sentence; 409 when --invocation names a closed run.
    AuditCitation {
        /// The audited citation's block id (from `resource show --provenance`).
        block: uuid::Uuid,
        /// The cited source — a resource ref (UUID or decorated `slug-<uuid>`). Only
        /// resource-kind sources are auditable.
        #[arg(long)]
        source: String,
        /// Signed verdict in [-1.0, 1.0]: how much this source supports the specific
        /// connection the citation claims — never whether the claim is true.
        #[arg(long, allow_negative_numbers = true)]
        value: f64,
        /// Optional free-text rationale, recorded on the ledger row.
        #[arg(long)]
        reason: Option<String>,
        /// Per-act authorship + invocation-correlation flags.
        #[command(flatten)]
        act: ActArgs,
    },
    /// Delete a resource (soft-delete via the API).
    ///
    /// Sets `is_active = false` server-side; the row is preserved. Removing a
    /// projected file from disk with `rm` is just a local cache miss and has no
    /// server effect — run `temper resource delete` to actually delete, then
    /// `temper pull <context>` to re-materialize state on a fresh device.
    /// Delete is non-interactive on all surfaces — there is no confirmation
    /// prompt. `--force` is vestigial (a no-op holdover from the pre-cloud
    /// local-mode TTY gate); it is accepted for clarity but changes nothing.
    Delete {
        /// Resource ref: a UUID or the decorated `slug-<uuid>` form
        r#ref: String,
        /// Skip the local-file confirmation prompt
        #[arg(long)]
        force: bool,
        /// Per-act authorship + invocation-correlation flags.
        #[command(flatten)]
        act: ActArgs,
    },
    /// Reassign a resource's owner (mis-attribution self-fix, or a team admin
    /// acting over a resource scoped to their team).
    ///
    /// Sends a `POST /api/resources/{id}/reassign` request via `temper-client`.
    Reassign {
        /// Resource ref: a UUID or the decorated `slug-<uuid>` form
        r#ref: String,
        /// Recipient profile UUID
        #[arg(long)]
        to: String,
    },
    /// Grant a capability on a resource to a profile or team (system-admin, a can_grant
    /// holder, or the resource owner).
    Grant {
        /// Resource ref: a UUID or the decorated `slug-<uuid>` form.
        r#ref: String,
        /// Grant to this profile (UUID). Mutually exclusive with `--to-team`.
        #[arg(long = "to-profile")]
        to_profile: Option<uuid::Uuid>,
        /// Grant to this team: a team slug (optionally `+`-prefixed), a decorated
        /// `slug-<uuid>` ref, or a team UUID. Mutually exclusive with `--to-profile`.
        #[arg(long = "to-team")]
        to_team: Option<String>,
        /// Grant read.
        #[arg(long)]
        read: bool,
        /// Grant write (implies read).
        #[arg(long)]
        write: bool,
        /// Grant delegated-grant authority (implies read).
        #[arg(long)]
        grant: bool,
    },
    /// Revoke a capability grant on a resource (system-admin, a can_grant holder, or the owner).
    Revoke {
        /// Resource ref: a UUID or the decorated `slug-<uuid>` form.
        r#ref: String,
        /// Revoke this profile's grant (UUID). Mutually exclusive with `--from-team`.
        #[arg(long = "from-profile")]
        from_profile: Option<uuid::Uuid>,
        /// Revoke this team's grant: a team slug (optionally `+`-prefixed), a decorated
        /// `slug-<uuid>` ref, or a team UUID. Mutually exclusive with `--from-profile`.
        #[arg(long = "from-team")]
        from_team: Option<String>,
    },
    /// Set a facet property on a resource (cloud-mode-only API write).
    ///
    /// Sends a `POST /api/facets` request via `temper-client`.
    Facet {
        /// Resource ref: a UUID or the decorated `slug-<uuid>` form
        r#ref: String,
        /// The facet's typed value payload, as a JSON string.
        #[arg(long)]
        values: String,
        /// Facet weight (default: 1.0)
        #[arg(long)]
        weight: Option<f64>,
        /// Per-act authorship + invocation-correlation flags.
        #[command(flatten)]
        act: ActArgs,
    },
    /// List the live facets of a resource — one row per assert, with weights.
    ///
    /// Sends `GET /api/resources/{id}/facets`. This is the faithful view: `resource show` carries a
    /// facet inside `open_meta` collapsed to a single value, newest-wins, with the weight dropped and
    /// any sibling row hidden. `facet_set` appends rather than upserts, so a resource can legitimately
    /// carry several live facet rows — this is where you see all of them.
    ///
    /// Not to be confused with the `facets` key in `resource list`'s response envelope, which is
    /// search-style aggregate counts over the listed set, not properties of a resource.
    Facets {
        /// Resource ref: a UUID or the decorated `slug-<uuid>` form
        r#ref: String,
    },
}

#[derive(Subcommand, Debug)]
// The same reasoning as `Commands`: `Set` now flattens two arg groups beside `Get`'s one ref.
#[expect(
    clippy::large_enum_variant,
    reason = "clap arg-definition enum, parsed once"
)]
pub enum ResourceMetaAction {
    /// Read a resource's frontmatter — both tiers, body untouched.
    ///
    /// 404 when the resource is absent or unreadable.
    Get {
        /// Resource ref: a UUID or the decorated `slug-<uuid>` form
        r#ref: String,
    },
    /// Replace a resource's frontmatter — the metadata-only PUT, over the open tier and, with
    /// `--managed`, the managed one.
    ///
    /// Merge semantics (observed at the backend, not inherited from the route's
    /// comment): every key you name is overwritten, every key you omit is preserved —
    /// a named open-tier key set to null reads back as absent. No body revise, no
    /// re-chunk, no re-embed. 403 when the resource is readable but not modifiable;
    /// 404 when absent or unreadable.
    Set {
        /// Resource ref: a UUID or the decorated `slug-<uuid>` form
        r#ref: String,
        /// Managed (temper-) frontmatter as a JSON object string — the closed
        /// vocabulary only; an unknown temper-* key is refused client-side, there
        /// is no catch-all. Named keys overwrite; omitted keys are preserved, so
        /// omitting the flag (the same as '{}') leaves the managed tier untouched.
        /// NOTE: a managed key set to null is a silent NO-OP (deserialized to
        /// absent → preserved by the backend merge); there is no clear channel on
        /// the managed tier.
        #[arg(long)]
        managed: Option<String>,
        /// Open (caller-defined) frontmatter as a JSON object string. Named keys
        /// overwrite; omitted keys are preserved (the additive channel is
        /// `resource update --open-meta-add`). A named key set to null reads back
        /// as absent.
        // `--open-meta` is a hidden alias: `resource update` spells this tier that way, and a
        // caller moving between the two commands should not have to remember which is which.
        #[arg(long, alias = "open-meta", required = true)]
        open: String,
        /// Meta expectations that make this write conditional.
        #[command(flatten)]
        expect: ExpectArgs,
        /// Per-act authorship + invocation-correlation flags.
        #[command(flatten)]
        act: ActArgs,
    },
}

#[derive(Subcommand)]
pub enum DataArtifactAction {
    /// List data artifacts owned by a resource.
    ///
    /// With `--limit`, answers one bounded page as `{"artifacts": [...], "next": {...} | null}`;
    /// continue by passing `next.created` and `next.artifact_id` back as `--after-created` and
    /// `--after-id`, with the same filters and `--order`. `next` is `null` on the last page.
    /// Prefer `--limit`. Without `--limit`, answers every artifact as a bare array; that
    /// unbounded default is retiring.
    List {
        /// Resource ref: a UUID or the decorated `slug-<uuid>` form
        r#ref: String,
        /// Filter by the bare family name (e.g. `"measurement"`)
        #[arg(long)]
        kind: Option<String>,
        /// Filter by selection intent: `"current"`, `"member"`, or `"pinned"`
        #[arg(long)]
        intent: Option<String>,
        /// Include folded (superseded) artifacts in the result. Default: false.
        #[arg(long)]
        include_folded: bool,
        /// Return per-family counts instead of full artifacts. No content hydration. Not
        /// paged: conflicts with --limit, --order, --after-created and --after-id.
        #[arg(long, conflicts_with_all = ["limit", "order", "after_created", "after_id"])]
        counts: bool,
        /// Answer one page of at most this many artifacts, 1 to 200, in the envelope
        /// `{"artifacts": [...], "next": ... | null}`. Out of range is refused, never clamped.
        #[arg(long)]
        limit: Option<u32>,
        /// Direction of a bounded page over (created, id): asc, oldest first (the default), or
        /// desc, newest first. Requires --limit; keep it the same on every page of one walk.
        #[arg(long, value_enum)]
        order: Option<CliSortOrder>,
        /// Continue after this position: the previous page's `next.created` (RFC 3339), passed
        /// back exactly. Requires --limit and --after-id.
        #[arg(long)]
        after_created: Option<chrono::DateTime<chrono::Utc>>,
        /// Continue after this position: the previous page's `next.artifact_id`. Requires
        /// --limit and --after-created.
        #[arg(long)]
        after_id: Option<uuid::Uuid>,
    },
    /// Show a single data artifact by ID
    Show {
        /// Resource ref: a UUID or the decorated `slug-<uuid>` form
        r#ref: String,
        /// Artifact ID (UUID)
        artifact_id: String,
    },
    /// Read a single data artifact by its own id — the flat read, no owning-resource
    /// address needed (`GET /api/data-artifacts/{id}`).
    ///
    /// The peer of `resource show`: works when the owning resource's address is not at
    /// hand, and answers folded (superseded) artifacts by their own id.
    Get {
        /// Artifact ref: a UUID or the decorated `slug-<uuid>` form
        artifact: String,
    },
    /// Ask one shape's artifacts what they hold, and print the matching artifacts, whole, one
    /// bounded page at a time (`POST /api/data-artifacts/ask`)
    ///
    /// The ask names a shape by id and predicates over the paths that shape declares (read them
    /// with `data-artifact schema show <shape-id>`). Send it whole with `--ask`, or build it with
    /// `--shape` and one `--where` per predicate; the two forms send the same document. The answer
    /// is `{shape, artifacts, oversized, population, ordered_by, next, amended_since}`, oldest
    /// first. To count the first page's `population`, the page reads the whole population, outside
    /// its read budget. To continue, run the same ask with `--after` set to the previous page's
    /// `next`, passed back exactly; only `next: null` ends the answer, and a page may hold no
    /// artifacts yet carry a `next` when it stopped on its read budget. An artifact in `oversized`
    /// is too large or too deeply nested for a page (content more than 96 arrays or objects deep),
    /// and the page goes on: read it whole with `data-artifact get <artifact-id>`, though a
    /// client's own nesting limit can refuse that read too when the content nests very deeply, and
    /// on the hosted deployment that read is refused when the response carrying the artifact, with
    /// its content as storage serves it, is longer than the platform's response cap (storage
    /// prints some numbers longer than they were committed).
    ///
    /// This is an enumeration, and `data-artifact list` is addressed. An ask reads across every
    /// resource you can see in the shape's home, and like listing and search it leaves out a
    /// resource still ingesting, or one whose ingest ended without finishing. `list <resource>`
    /// names one resource and answers its artifacts even then. To find the resources that own
    /// matching artifacts rather than the artifacts, use `temper query` with `list-resources-with`
    /// (or `find-resources-with`, to pipe them into another stage).
    Ask {
        /// The ask as JSON — `{"shape": "<id>", "predicates": [...], ...}` — inline, `@<path>` to
        /// read a file, or `-` to read stdin. Not with --shape or --where.
        #[arg(long, conflicts_with_all = ["shape", "predicates"], required_unless_present = "shape")]
        ask: Option<String>,
        /// The shape to ask, by id: the ask's `shape`, with no other field but the predicates
        /// --where gives.
        #[arg(long)]
        shape: Option<String>,
        /// One predicate as JSON, `{"path": ["unit"], "op": {"op": "contains", "values": ["ms"]}}`
        /// — a path of object keys and an operator (`has_key`, `contains`, `compare`). Repeatable;
        /// the predicates AND. Requires --shape.
        #[arg(long = "where", value_name = "PREDICATE", requires = "shape")]
        predicates: Vec<String>,
        /// How many matching artifacts the page examines, 1 to 200 (default 50). Out of range is
        /// refused, never clamped.
        #[arg(long)]
        limit: Option<u32>,
        /// Continue after this position: the previous page's `next`, as JSON
        /// (`{"created": "...", "artifact_id": "..."}`), passed back exactly with the same ask.
        #[arg(long)]
        after: Option<String>,
    },
    /// Commit one data artifact to a resource
    Commit {
        /// Resource ref: a UUID or the decorated `slug-<uuid>` form
        r#ref: String,
        /// The bare family name (e.g. `"measurement"`)
        #[arg(long)]
        kind: String,
        /// Namespace override for the family name: `kb_profiles:<uuid>` or
        /// `kb_teams:<uuid>`. Omit to let the server default it from the resource's home.
        #[arg(long)]
        kind_owner: Option<String>,
        /// Selection intent: `"current"`, `"member"`, or `"pinned"`
        #[arg(long)]
        intent: String,
        /// Ordering among peers. Meaningful for `member`; carried for all. Default: 0.0
        #[arg(long, default_value_t = 0.0)]
        precedence: f64,
        /// Content source: `@<path>` (file), `-` (stdin), or omitted for implicit stdin.
        /// The content must be valid JSON.
        #[arg(long)]
        content: Option<String>,
        /// Artifact IDs this commit supersedes (UUIDs). Repeatable: `--supersedes <id> --supersedes <id>`
        #[arg(long)]
        supersedes: Vec<String>,
        #[command(flatten)]
        act: ActArgs,
    },
    /// Declare and inspect data-artifact shapes (the schema registry)
    Schema {
        #[command(subcommand)]
        action: SchemaAction,
    },
}

#[derive(Subcommand)]
#[expect(
    clippy::large_enum_variant,
    reason = "clap arg-definition enum, parsed once"
)]
pub enum SchemaAction {
    /// List live shapes declared for a home anchor — what families are governed and how.
    /// Exactly one of `--context` / `--cogmap`: a shape's family is homed in one anchor kind.
    List {
        /// Context ref: a UUID or the `@owner/slug` / `+team-slug/slug` form
        #[arg(long)]
        context: Option<String>,
        /// Cognitive-map ref: a UUID or the decorated `slug-<uuid>` form. Mutually
        /// exclusive with --context.
        #[arg(long)]
        cogmap: Option<String>,
    },
    /// Show a single shape by its ID — the schema, version, enforcement mode, and `askable`, every
    /// path an artifact ask may name
    Show {
        /// Shape ref: a UUID or the decorated `slug-<uuid>` form
        r#ref: String,
    },
    /// Declare a shape for a data-artifact family within a context or cognitive-map home.
    ///
    /// Gated on authoring authority over the home. Exactly one of the positional
    /// context ref / `--cogmap`. The schema content is read from
    /// `--content @<path>`, `--content -` (stdin), or piped stdin — the same convention as
    /// `data-artifact commit`. The content must be a field tree (a subset of JSON Schema 2020-12; see the data-artifacts skill for the vocabulary).
    Declare {
        /// Context ref: a UUID or the `@owner/slug` / `+team-slug/slug` form. Mutually
        /// exclusive with --cogmap — exactly one home.
        r#ref: Option<String>,
        /// Cognitive-map ref: a UUID or the decorated `slug-<uuid>` form. Mutually
        /// exclusive with the positional context ref.
        #[arg(long)]
        cogmap: Option<String>,
        /// The bare family name (e.g. `"measurement"`)
        #[arg(long)]
        kind: String,
        /// Namespace override for the family name: `kb_profiles:<uuid>` or
        /// `kb_teams:<uuid>`. Omit to let the server default it from the home — which
        /// refuses on an empty context (no homed resource to default from).
        #[arg(long)]
        kind_owner: Option<String>,
        /// Enforcement mode: `advisory` (default — non-conforming commits succeed and are
        /// recorded) or `enforcing` (non-conforming commits are refused)
        #[arg(long, value_enum, default_value_t = CliEnforcementMode::Advisory)]
        enforcement: CliEnforcementMode,
        /// Content source: `@<path>` (file), `-` (stdin), or omitted for implicit stdin.
        /// The content must be valid JSON (a field tree: a subset of JSON Schema 2020-12; see the data-artifacts skill).
        #[arg(long)]
        content: Option<String>,
        #[command(flatten)]
        act: ActArgs,
    },
}

#[derive(Debug, Clone, Copy, clap::ValueEnum)]
pub enum CliEnforcementMode {
    /// Non-conforming commits succeed and are recorded as non-conforming
    Advisory,
    /// Non-conforming commits are refused, and the refusal carries what failed
    Enforcing,
}

#[derive(Subcommand)]
pub enum ContextAction {
    /// Subscribe to a context locally so `temper pull` materializes it. Local
    /// config only — this does NOT create the context on the server (use
    /// `context create`) and has no server/RBAC effect.
    Subscribe {
        /// Context name to subscribe to
        name: String,
    },
    /// Unsubscribe from a context locally (drops it from the local pull set).
    /// Local config only — no server effect.
    Unsubscribe { name: String },
    /// Create a new context on the server
    Create {
        /// Context name to create
        name: String,
        /// Owner of the context: `@me` (default) or `+<team-slug>` for a
        /// team-owned context (requires owner/maintainer on the team).
        #[arg(long)]
        owner: Option<String>,
    },
    /// List the contexts you can see on the server (with owner ref + resource counts)
    List {
        /// List retired contexts you ADMINISTER, instead of the contexts you can read. A
        /// retired context is invisible to the read path by construction (that is what
        /// retirement means), so this is a different axis, not a filter over the same rows —
        /// you see a retired context here only if you could have retired it yourself.
        #[arg(long)]
        retired: bool,
    },
    /// When you last changed something in each context you can read, newest first. Only your
    /// own authored changes count: an agent writing under your profile counts, a machine client
    /// or a teammate does not, and nothing the system computes does.
    Activity,
    /// Share a context into a team's read-reach. Requires that you administer the context
    /// (own it, or manage its owning team) AND manage the target team (owner/maintainer), OR
    /// that you are an instance administrator. The context ref is a UUID or the
    /// `@handle/slug` / `+team-slug/slug` form (from `context list`); `@me` shorthand is not accepted.
    Share {
        /// Context ref: a UUID or `@handle/slug` / `+team-slug/slug`.
        context: String,
        /// Team to share into: a team slug (optionally `+`-prefixed) or a team UUID.
        team: String,
    },
    /// List the teams a context is shared into, each team's id and slug: the share half of "how
    /// does this person read this context?". Answered only to whoever may share or unshare the
    /// context (its owner, a manager of its owning team, or an instance administrator outside
    /// someone else's personal context), and it names every team the context is shared into,
    /// including teams you cannot read and deleted teams. An instance administrator stopped at
    /// someone else's personal context is told whose it is, as share and unshare tell them; anyone
    /// else is told it was not found. The context ref is a UUID or the `@me/slug` /
    /// `@handle/slug` / `+team-slug/slug` form.
    Shares {
        /// Context ref: a UUID or `@me/slug` / `@handle/slug` / `+team-slug/slug`.
        context: String,
    },
    /// Unshare a context from a team (same authority as `share`).
    Unshare {
        /// Context ref: a UUID or `@handle/slug` / `+team-slug/slug`.
        context: String,
        /// Team to unshare: a team slug (optionally `+`-prefixed) or a team UUID.
        team: String,
    },
    /// Transfer a context's ownership to a team — the single path to shared authorship
    /// (read-sharing stays `share`; writing into a context requires team ownership).
    Transfer {
        /// Context ref: a UUID or `@me/slug` / `@handle/slug` / `+team-slug/slug`.
        context: String,
        /// Target team: a team slug (optionally `+`-prefixed) or a team UUID.
        team: String,
    },
    /// Retire a context.
    ///
    /// This is REVERSIBLE. The context stops being visible on the read path and stops being
    /// writeable, but every row it homes is preserved untouched — nothing is deleted, and the
    /// slug is freed for immediate reuse (a fresh context can be created under the old name
    /// right away). `temper context restore` undoes it.
    ///
    /// The command prints the context id and the mangled ref (`<slug>-retired`, suffixed if
    /// that was taken) that `restore` accepts — the original `@owner/slug` no longer resolves
    /// once the row is hidden and the slug has moved, so that printed ref is the only address
    /// left for it.
    Delete {
        /// Context ref: a UUID or `@me/slug` / `@handle/slug` / `+team-slug/slug`.
        context: String,
    },
    /// Restore a retired context, reversing `temper context delete`.
    ///
    /// `context` must be a UUID or the **mangled** ref that `delete` printed — NOT the original
    /// ref the context had before retirement. The read floor hides a retired context by
    /// construction and its slug has moved, so the original address no longer names the row;
    /// only the mangled ref (or the bare id) still resolves. `temper context list --retired`
    /// also prints it if you did not keep the output from `delete`.
    Restore {
        /// Context ref: a UUID, or the mangled ref `delete` printed (NOT the original ref).
        context: String,
    },
    /// Rename a context. The slug is derived from the new name — there is no separate
    /// `--slug`.
    ///
    /// THIS RE-ADDRESSES THE CONTEXT. After renaming `@me/temper` to "Temper KB", the ref
    /// `@me/temper` no longer resolves and `@me/temper-kb` does. Every stored `@owner/slug`
    /// string held by anyone, anywhere, is stale — scripts, agent instructions, bookmarks. Use
    /// the `context_ref` in the output as the address from now on (a context UUID never
    /// changes, and is the stable thing to store).
    ///
    /// Local state is NOT updated: the vault's projected context directory keeps its old name
    /// (the next `temper pull` writes a second, new-named directory beside it, and the old one
    /// survives with stale files), and a `sync.subscriptions.contexts` entry naming the old
    /// slug silently stops matching. Refresh them yourself — re-subscribe with the new ref, and
    /// re-run `temper pull` / `temper skill`.
    Rename {
        /// Context ref: a UUID or `@me/slug` / `@handle/slug` / `+team-slug/slug`.
        context: String,
        /// The new display name. The new slug is derived from it.
        #[arg(long)]
        name: String,
    },
    /// Orient in a context by its REGIONS: the distilled, region-level view of everything homed
    /// there, most salient first. The fastest way to see what a context is about without reading
    /// any single resource in it.
    ///
    /// An empty `regions` is not one situation, and `emptiness` names which: `never_clustered`
    /// (nothing has been materialized yet — run `context materialize`), `nothing_visible`
    /// (materialized, but it formed no regions, or none of them holds anything you can read — the
    /// two are one answer on purpose, so this is not by itself a permissions problem),
    /// `lens_narrowed` (your `--lens` matched none of the `population` regions you can see here),
    /// or `unreadable_or_absent`.
    Shape {
        /// Context ref: a UUID or `@me/slug` / `+team-slug/slug`.
        context: String,
        /// Optional lens ref to narrow the read; omit for all lenses.
        #[arg(long)]
        lens: Option<String>,
    },
    /// Per-region analytics for a context: centrality, content cohesion, internal tension,
    /// reference standing, telos alignment.
    #[command(name = "region-metrics")]
    RegionMetrics {
        /// Context ref: a UUID or `@me/slug` / `+team-slug/slug`.
        context: String,
        /// Optional lens ref to narrow the read; omit for all lenses.
        #[arg(long)]
        lens: Option<String>,
    },
    /// Context-level staleness: when the shape was last materialized, the latest touch you can see
    /// to its regions and edges, and whether the read is stale.
    ///
    /// Three fields, not the five of `temper cogmap analytics` — a context has no charter resource
    /// and no regulation set, so there is nothing there to report rather than nothing found.
    /// Staleness is reported, never blocking: a stale read is still a read.
    Analytics {
        /// Context ref: a UUID or `@me/slug` / `+team-slug/slug`.
        context: String,
    },
    /// A context's changes after a position, in commit order.
    ///
    /// Each entry is a pointer — kind, subject (table and id), actor, time and act — never
    /// content: read the subject with its own command. A change to a content block names its
    /// resource as the subject and the block as `block`. Omit `--after` to start: the answer has no
    /// entries and a `through` at the present. Pass an answer's `through` as `--after` to resume,
    /// and keep reading while `has_more` is true. A position is opaque and valid only for the
    /// context it was issued for.
    ///
    /// A change hint, not a cache-invalidation guarantee: the feed never announces an erasure or a
    /// scrub, so a mirror must periodically re-read the subjects it holds and drop what is refused.
    ///
    /// The consumer contract: record `through` before reading the bodies an answer points at, never
    /// after, or a change that commits in between is lost. An edge entry names the edge, not its
    /// endpoints, and an edge is in the feed of its own home context only. That home is the
    /// source's home when the edge is asserted: a later move of the source leaves the edge where
    /// it was. `resource_departed` is a deletion or a move, without saying which. A property scrub
    /// is not announced, so re-read what you hold periodically: `open_meta` keys with
    /// `resource list --ids … --with open-meta`, facet asserts with `resource facets`, which
    /// covers facet asserts only. `resource list --ids` is the cheap periodic sweep.
    Changes {
        /// Context ref: a UUID or `@me/slug` / `+team-slug/slug`.
        context: String,
        /// The `through` of an earlier answer for this context. Omit to start.
        #[arg(long)]
        after: Option<String>,
        /// Page bound, 1..=1000 (default 100). Outside that range is refused, never clamped.
        #[arg(long)]
        limit: Option<i32>,
        /// Keep only this change kind (a ledger event-type name). Repeat for several.
        #[arg(long = "kind")]
        kinds: Vec<String>,
    },
    /// Re-form a context's regions when enough has changed since the last materialize. Below the
    /// threshold this is a safe no-op (`materialized: false`). Requires write access to the context.
    Materialize {
        /// Context ref: a UUID or `@me/slug` / `+team-slug/slug`.
        context: String,
        /// Formation-event threshold to gate on; omit for the default.
        #[arg(long)]
        threshold: Option<i64>,
    },
    /// Read a context's formation drift since its last materialize — the read peer of
    /// `context materialize`: how many formation events are pending, and whether the
    /// threshold clears. Deny is 404 (absent and unreadable collapsed — no existence oracle).
    MaterializeDelta {
        /// Context ref: a UUID or `@me/slug` / `+team-slug/slug`.
        context: String,
        /// Threshold to gate the delta against; omit for the server default.
        #[arg(long)]
        threshold: Option<i64>,
    },
    /// Show one context by ref.
    ///
    /// Wraps `GET /api/contexts/{id}` (a decorated ref is resolved first).
    Show {
        /// Context ref: `@me/<slug>`, `@<handle>/<slug>`, `+<team-slug>/<slug>`, or a UUID
        context: String,
    },
}

#[derive(Subcommand, Debug)]
pub enum AuthAction {
    /// Log in via browser OAuth (PKCE flow)
    Login,
    /// Store a JWT directly, reading from stdin (avoids shell-history /
    /// `ps` / `/proc` leakage). Usage:
    ///   temper auth export-token | temper auth token
    ///   pbpaste | temper auth token
    Token {
        /// Identity provider (default: auth0). Accepts `auth0` or
        /// `auth0:DOMAIN` for custom Auth0 tenants.
        #[arg(long, default_value = "auth0")]
        provider: String,
    },
    /// Clear stored credentials
    Logout,
    /// Show current auth status
    ///
    /// Reports `api_url` — where this CLI sends requests and presents any grant it holds (`TEMPER_API_URL`, else `[cloud] api_url`) — whether or not you are signed in.
    Status,
    /// Export a refreshed access token.
    ///
    /// Token goes to stdout (plain JWT, pipeable); security warning goes to
    /// stderr. Pipe into a cloud session's secret manager as `TEMPER_TOKEN`.
    /// Token is ~24h lifetime with no early-revoke — re-export to renew.
    ExportToken,
    /// Request system access (the invite_only gate). Reviewed by an admin.
    RequestAccess {
        /// Message for the admin reviewing your request.
        #[arg(long)]
        message: Option<String>,
    },
    /// Withdraw your pending system-access request.
    WithdrawRequest,
    /// Ask an admin to reconsider a revocation. Does not restore access by itself.
    RequestReview {
        /// Message for the admin reviewing the revocation (e.g. why you should be reinstated).
        #[arg(long)]
        message: Option<String>,
    },
    /// Show this deployment's public access settings: its access mode and terms of service.
    ///
    /// Wraps `GET /api/access/settings`.
    Settings,
}

#[derive(Debug, clap::Subcommand)]
pub enum SlackAction {
    /// Disconnect your Slack account from this temper profile.
    Disconnect,
}

#[derive(Subcommand)]
pub enum TeamAction {
    /// Accept a team invitation by its token. Only the account whose verified email the
    /// invitation names can accept it.
    Join {
        /// Invitation token (from `temper invitations`).
        token: String,
    },
    /// Invite an email to a team
    /// (a team manager or a system admin; on a personal team, its owner only).
    Invite {
        /// Team slug (optionally `+`-prefixed) or UUID.
        team: String,
        /// Email address to invite.
        email: String,
        /// Role to grant on acceptance: owner | maintainer | member | watcher, up to the
        /// inviter's own rank on the team.
        #[arg(long)]
        role: String,
    },
    /// Decline a team invitation by its token.
    Decline {
        /// Invitation token.
        token: String,
    },
    /// List pending invitations for a team
    /// (a team manager or a system admin; on a personal team, its owner only).
    Invitations {
        /// Team slug (optionally `+`-prefixed) or UUID.
        team: String,
    },
    /// Revoke (withdraw) a pending invitation
    /// (a team manager or a system admin; on a personal team, its owner only).
    Uninvite {
        /// Team slug (optionally `+`-prefixed) or UUID.
        team: String,
        /// Invitation UUID (from `temper team invitations`).
        invitation_id: String,
    },
    /// Show a team's detail and member roster
    Show {
        /// Team slug (optionally `+`-prefixed) or UUID
        team: String,
    },
    /// Leave a team you are a member of (removes your membership)
    Leave {
        /// Team slug (optionally `+`-prefixed) or UUID
        team: String,
    },
    /// Attach a child team under a parent team (a manager of both; a temper-system or gating-team
    /// parent, or a child with an auto-join or the gating team in or below it, a system admin)
    ///
    /// Every member of the child, at any role, then reads everything attached to the parent and
    /// its ancestors; the output lists them as `ancestors` (the child's whole live chain after the
    /// link). Also the way to give a team a second parent.
    Attach {
        /// Parent team slug (optionally `+`-prefixed) or UUID
        parent: String,
        /// Child team slug (optionally `+`-prefixed), decorated ref, or UUID
        child: String,
    },
    /// Move a team from one parent to another, in one act (a manager of the team and of `--to`)
    ///
    /// The new link is written before the old one is cut, so a refusal leaves the team where it was.
    /// The output lists `ancestors`, the team's live chain after the move.
    Reparent {
        /// The team being moved: slug (optionally `+`-prefixed) or UUID
        team: String,
        /// The current parent to leave (a team ref)
        #[arg(long)]
        from: String,
        /// The new parent to join (a team ref)
        #[arg(long)]
        to: String,
    },
    /// Restore a soft-deleted team (its owner, or a system admin)
    ///
    /// Every preserved membership, parent link and child's reach revives; the output lists them,
    /// and `ancestors`, every live team above the restored one.
    /// A system admin's act alone when the team keeps a link to temper-system or the gating team,
    /// or when it or any team below it, live or deleted, is an auto-join or the gating team.
    /// A deleted team is no longer in `team list`, so name it by UUID.
    Restore {
        /// Team UUID (or decorated ref)
        team: String,
    },
    /// Change a team's slug (an owner or maintainer; temper-system and the gating team, a system
    /// admin)
    ///
    /// Addresses change: `+old-slug/...` refs stop resolving, and refs written in content are not
    /// rewritten. UUID refs are unaffected.
    RenameSlug {
        /// Team slug (optionally `+`-prefixed) or UUID
        team: String,
        /// The new slug: a-z, 0-9 and `-`, starting with a letter or digit, at most 63 characters
        slug: String,
    },
    /// Detach a child team from a parent team (a manager of the parent or of the child, or a
    /// system admin)
    ///
    /// The child keeps its roster and only this link is cut; its members stop reaching what is
    /// attached to the parent. `temper team show <parent>` lists the parent's children.
    Detach {
        /// Parent team slug (optionally `+`-prefixed) or UUID
        parent: String,
        /// Child team slug, decorated ref, or UUID
        child: String,
    },
    /// Remove a member from a team (owner/maintainer)
    RemoveMember {
        /// Team slug or UUID
        team: String,
        /// Member profile UUID
        profile: String,
    },
    /// Change a member's role (a team owner/maintainer or a system admin; personal team: its owner)
    ///
    /// You can set roles up to your own and act on members up to your own rank; only a
    /// system admin changes an owner other than yourself. To hand a team over, grant `owner` to
    /// another member, then lower your own role.
    SetRole {
        /// Team slug or UUID
        team: String,
        /// Member profile UUID
        profile: String,
        /// New role: owner | maintainer | member | watcher (up to your own role)
        #[arg(long)]
        role: String,
    },
    /// Update a team's metadata (owner/maintainer)
    Update {
        /// Team slug (optionally `+`-prefixed) or UUID
        team: String,
        /// New display name
        #[arg(long)]
        name: Option<String>,
        /// New description
        #[arg(long)]
        description: Option<String>,
    },
    /// Soft-delete a team (its owner, or a system admin)
    Delete {
        /// Team slug (optionally `+`-prefixed) or UUID
        team: String,
    },
    /// Bulk-reassign a departing member's team-scoped resources (offboarding).
    ///
    /// Reassigns every resource owned by `--from` (a current or former member) and
    /// homed in a context this team owns, over to `--to` (who must be a team member).
    /// Contexts merely shared to the team are out of scope. Owner/maintainer only. Sends a `POST /api/teams/{id}/reassign` request via `temper-client`.
    Reassign {
        /// Team slug (optionally `+`-prefixed) or UUID
        team: String,
        /// Current owner (departing) profile UUID
        #[arg(long)]
        from: String,
        /// New owner profile UUID (must be a team member)
        #[arg(long)]
        to: String,
    },
    /// Create a team (you become its owner)
    Create {
        /// Globally-unique team slug
        slug: String,
        /// Display name (defaults to the slug)
        #[arg(long)]
        name: Option<String>,
        /// Parent team ref (`+slug`, bare slug, or UUID); creates a child team. Repeat for several
        /// parents (at most 16); you must manage each.
        #[arg(long)]
        parent: Vec<String>,
        /// Auto-join role for an "everyone" pool (admin-only): member/watcher
        #[arg(long = "auto-join-role")]
        auto_join_role: Option<String>,
    },
    /// Add a member to a team (owner/maintainer only)
    AddMember {
        /// Team ID (UUID)
        team: String,
        /// Profile ID (UUID)
        profile: String,
        /// Role to grant: owner/maintainer/member/watcher (up to your own role)
        #[arg(long)]
        role: String,
    },
    /// List the teams you are a member of
    List,
    /// Open a team's owned contexts to the people under one of its ancestors, close that opening,
    /// forbid it over a subtree, or list the openings you read through
    ///
    /// For people reading, never for automation: a machine principal is refused every act here and
    /// never reads through an opening. Readers may reference the opened material from homes they
    /// author; acting on it (writing, granting, sharing, subscribing, auditing) still needs
    /// membership.
    PublicWithin {
        #[command(subcommand)]
        action: PublicWithinAction,
    },
}

#[derive(Subcommand)]
pub enum PublicWithinAction {
    /// Open a team's owned contexts to an ancestor's subtree (a direct owner or maintainer of the
    /// team, and of the anchor or a system admin)
    ///
    /// The people on the anchor and on every live team beneath it then read every context the team
    /// owns. That audience grows as the anchor's subtree grows: every manager of a team under the
    /// anchor, identity-provider group sync and a system admin can add to it. Either side can close
    /// it at any time. An anchor whose subtree reaches everyone (temper-system, the gating team, or
    /// one holding an auto-join team) is a system admin's open.
    Open {
        /// The team whose owned contexts are opened: slug (optionally `+`-prefixed), decorated ref,
        /// or UUID
        team: String,
        /// The ancestor whose subtree reads them: slug, decorated ref, or UUID
        anchor: String,
    },
    /// Close an opening (a manager of either side, or a system admin)
    ///
    /// What readers already read is not recalled.
    Close {
        /// The opened team: slug, decorated ref, or UUID
        team: String,
        /// The anchor: slug, decorated ref, or UUID
        anchor: String,
    },
    /// Forbid or allow openings over a team and everything beneath it (its direct owner or a
    /// system admin; on temper-system, the instance-wide off, a system admin only)
    ///
    /// A forbid covers every team beneath by every path, and nothing beneath it lifts it. Rows are
    /// kept and confer again when the forbid is cleared.
    Policy {
        /// Team slug (optionally `+`-prefixed), decorated ref, or UUID
        team: String,
        /// forbid | allow
        #[arg(value_parser = ["forbid", "allow"])]
        setting: String,
    },
    /// List the openings that confer on you right now: each names the team you read and the anchor
    /// you read it through
    List,
}

#[derive(Subcommand)]
#[expect(
    clippy::large_enum_variant,
    reason = "clap requires arg fields inline on each variant (the Saml subcommand carries the wide Provision flag set); boxing is incompatible with the derive"
)]
pub enum AdminAction {
    /// Show system settings, or update them when any flag is provided
    Settings {
        /// Gating team slug recorded in instance settings. Ownership of this team does NOT
        /// by itself confer system-admin: `is_system_admin` reads the principal-governance
        /// grant and approved standing, nothing else
        #[arg(long = "gating-team")]
        gating_team_slug: Option<String>,
        /// Human-facing instance name
        #[arg(long = "instance-name")]
        instance_name: Option<String>,
        /// Terms-of-service version label
        #[arg(long = "terms-version")]
        terms_version: Option<String>,
        /// Terms-of-service resource URI
        #[arg(long = "terms-uri")]
        terms_resource_uri: Option<String>,
    },
    /// Promote a profile to system admin: grants principal-governance and, if needed, approved
    /// standing. Also adds an `owner` row on a team (defaults to the gating team) as a side effect
    Promote {
        /// Profile ID (UUID) to promote
        profile: String,
        /// Team ref for the side-effect `owner` row (`+slug`, bare slug, or UUID); defaults to
        /// the gating team. Not what confers admin
        #[arg(long)]
        team: Option<String>,
    },
    /// Demote a system admin — revoke its governance grant (the manual twin of `promote`)
    Demote {
        /// Profile ID (UUID) to demote
        profile: String,
    },
    /// Admit, revoke, deactivate, or reactivate a principal's system access
    Access {
        #[command(subcommand)]
        action: AdminAccessAction,
    },
    /// Review pending join requests
    Requests {
        #[command(subcommand)]
        action: AdminRequestsAction,
    },
    /// Read and close reconsideration requests from revoked principals
    Reviews {
        #[command(subcommand)]
        action: AdminReviewsAction,
    },
    /// The operator directory: who exists in this deployment, and their state.
    /// Lists denied principals (the default `needs-access` view) and resolves an
    /// email to a state card — the bridge into the strict-UUID admin acts
    Profiles {
        #[command(subcommand)]
        action: AdminProfilesAction,
    },
    /// Erase a resource or a principal, or scrub a resource's block history or one of its fields.
    /// Surveys by default; --execute acts. `retention` sets what a principal erasure keeps
    Erasure {
        #[command(subcommand)]
        action: AdminErasureAction,
    },
    /// Read the admin ledger: who granted what, to whom, and when
    ///
    /// Exactly one axis. `--subject` asks what was done TO a thing; `--actor` asks what a
    /// principal DID. A refusal is a 404 by design — on this surface "you may not read that"
    /// and "there is nothing there" are deliberately indistinguishable.
    Ledger {
        /// Subject axis: `<kind>:<uuid>`, e.g. `kb_resources:0199c3f1-...`
        #[arg(long, conflicts_with = "actor")]
        subject: Option<String>,
        /// Actor axis: a profile UUID. Your own acts are always readable; another's is an audit
        /// and requires admin.
        #[arg(long)]
        actor: Option<String>,
        /// Page size (server clamps to 200)
        #[arg(long)]
        limit: Option<i64>,
        #[arg(long)]
        offset: Option<i64>,
    },
    /// SAML provisioning: generate keys + emit the consistent env bundle and SQL (operator tooling).
    Saml {
        #[command(subcommand)]
        action: AdminSamlAction,
    },
    /// The upstream OpenID Connect sign-in connector: list, set and remove (system admin only;
    /// each change is recorded on the admin ledger).
    Oidc {
        #[command(subcommand)]
        action: AdminOidcAction,
    },
    /// Register and rotate machine (client_credentials) principals
    Machine {
        #[command(subcommand)]
        action: AdminMachineAction,
    },
    /// Administer Slack account links
    Slack {
        #[command(subcommand)]
        action: AdminSlackAction,
    },
    /// Administer teams: the acts only a system admin takes
    Team {
        #[command(subcommand)]
        action: AdminTeamAction,
    },
    /// Provision connections — temper's authed link to a remote system (GitHub, Linear)
    Connection {
        #[command(subcommand)]
        action: AdminConnectionAction,
    },
    /// Manage subscriptions — a team/context/cogmap subscribes to a connection's events
    Subscription {
        #[command(subcommand)]
        action: AdminSubscriptionAction,
    },
    /// Re-embed chunks whose vectors were produced by an older model (the drain does the work)
    ///
    /// Nothing is destroyed: a stale vector stays searchable until a fresh one replaces it. Staleness
    /// is derived, not marked, so this is idempotent and safe to re-run. Start with --dry-run.
    Reembed {
        /// Re-embed just this resource (UUID or decorated ref)
        #[arg(long)]
        resource: Option<String>,
        /// Re-embed every stale resource in this context (`@me/slug`, `+team/slug`, or UUID)
        #[arg(long)]
        context: Option<String>,
        /// Re-embed everything stale. Must be asked for by name — never the default.
        #[arg(long)]
        all: bool,
        /// Max resources to enqueue in this call (walk the index in bounded steps)
        #[arg(long)]
        limit: Option<i32>,
        /// Report what is stale without enqueuing anything
        #[arg(long = "dry-run")]
        dry_run: bool,
    },
    /// Run one bounded, resumable corpus re-blocking step: re-block resources under the current
    /// chunking policy
    ///
    /// Survey first with --dry-run, then run without it, then survey again to verify. Exactly one
    /// scope: --resource re-blocks one resource, --context every candidate homed in that context
    /// you can read, --all the whole deployment (requires system-administrator standing, and must
    /// be asked for by name — never the default). Prints the receipt: one outcome row per
    /// candidate, per-class counts, the batch correlation id, and the resume cursor.
    Reblock {
        /// Re-block just this resource (UUID or decorated ref)
        #[arg(long)]
        resource: Option<String>,
        /// Re-block every candidate homed in this context (`@me/slug`, `+team/slug`, or UUID)
        #[arg(long)]
        context: Option<String>,
        /// Re-block deployment-wide. Requires system-administrator standing. Must be asked for
        /// by name — never the default.
        #[arg(long)]
        all: bool,
        /// Survey what would change without changing anything
        #[arg(long = "dry-run")]
        dry_run: bool,
        /// Max candidates this call considers (a conservative default applies; walk in
        /// bounded steps)
        #[arg(long)]
        limit: Option<i64>,
        /// Resume from the previous receipt's cursor (the candidate id to start after)
        #[arg(long)]
        after_id: Option<uuid::Uuid>,
    },
}

/// The erasure family's operator acts (system admin only). Each act surveys by default: it asks
/// the survey door what the act would do and records nothing. Only `--execute` acts, and then once:
/// it is never retried. The default is the survey because forgetting a flag must never be the
/// thing that erases. The answer prints in full — targets, remainder, ledger remainder, refusal
/// reason — and a refused act exits non-zero. A caller who is not a system admin is answered 404
/// (never 403), whatever the subject.
#[derive(Subcommand, Debug)]
pub enum AdminRetentionAction {
    /// List the categories a person erasure keeps
    List,
    /// Keep a category, replacing the category's existing policy. The erasure record names it
    /// `retained under policy <name>`. Nothing deletes kept data when the period ends
    Set {
        /// The category to keep
        #[arg(value_enum)]
        category: CliRetentionCategory,
        /// The policy's name: a slug (lower-case letters, digits, hyphens)
        #[arg(long)]
        name: String,
        /// The stated basis, e.g. "GDPR 17(3)(e) / CCPA 105(d)(1)"
        #[arg(long)]
        basis: String,
        /// The period, as an interval, e.g. "1 year" or "90 days"
        #[arg(long)]
        period: String,
    },
    /// Stop keeping a category
    Remove {
        /// The category to stop keeping
        #[arg(value_enum)]
        category: CliRetentionCategory,
    },
}

#[derive(Debug, clap::Subcommand)]
pub enum AdminErasureAction {
    /// The deployment's retention policy: what a person erasure keeps, by category, each with a
    /// stated basis and period. Empty by default, and the act then keeps nothing. Only free text
    /// and replay evidence can be kept; identifiers and credentials cannot
    Retention {
        #[command(subcommand)]
        action: AdminRetentionAction,
    },
    /// Erase a resource. The survey counts the blocks, revisions, chunks, artifacts and edges the
    /// act would reach, and names what it would leave as remainder
    Resource {
        /// The resource (UUID or decorated ref)
        resource: String,
        /// A related blob to strike with the resource; it must be in the survey's remainder.
        /// Repeatable; only with --execute
        #[arg(long = "also-strike-blob", requires = "execute")]
        also_strike_blobs: Vec<uuid::Uuid>,
        /// Erase the resource. Without it, the command only surveys
        #[arg(long)]
        execute: bool,
    },
    /// Erase a principal, named by its pseudonym UUID
    Principal {
        /// The principal, as its pseudonym UUID
        subject: uuid::Uuid,
        /// The operator's opaque request reference (the DSAR record's UUID). Required with
        /// --execute; a survey takes none
        #[arg(long = "request-reference", requires = "execute")]
        request_reference: Option<uuid::Uuid>,
        /// Erase the principal. Without it, the command only surveys
        #[arg(long, requires = "request_reference")]
        execute: bool,
    },
    /// Scrub the revision history of named blocks of a resource
    BlockHistory {
        /// The resource (UUID or decorated ref)
        resource: String,
        /// A block of the resource whose history is scrubbed. Repeatable; at least one
        #[arg(long = "block", required = true)]
        blocks: Vec<uuid::Uuid>,
        /// Scrub the history. Without it, the command only surveys
        #[arg(long)]
        execute: bool,
    },
    /// Scrub the history of one field of a resource (its title, its origin URI, or a property
    /// family) while the resource survives. With no --field, list the fields and property families
    /// to choose from: handles, counts, dates, profile ids and the sensitivity sweep's flags, never
    /// a key or a value. Today's value is kept unless --clear says it is part of the leak
    Field {
        /// The resource (UUID or decorated ref)
        resource: String,
        /// The field: title, origin_uri, property (with --family) or properties (every family's
        /// prior history; never cleared). Without it, the command lists the families
        #[arg(long, value_enum)]
        field: Option<CliScrubField>,
        /// The property family's handle, from the listing. Only with --field property
        #[arg(long, requires = "field")]
        family: Option<uuid::Uuid>,
        /// Today's value is part of the leak: clear it first, then redact every value the field
        /// held. Without it, today's value is kept and only earlier values are redacted
        #[arg(long, requires = "field")]
        clear: bool,
        /// Scrub the field. Without it, the command only surveys
        #[arg(long, requires = "field")]
        execute: bool,
    },
}

#[derive(Debug, clap::Subcommand)]
pub enum AdminMachineAction {
    /// Register a machine principal: creates its agent profile, emitters, and the reach you
    /// specify — no other team membership. Run this BEFORE the machine's first call.
    ///
    /// System admin only. Refused on an instance that runs temper's own authorization server,
    /// where an externally issued client id could never authenticate: use `issue` there.
    Provision {
        /// The IdP client id (Auth0 M2M application client id)
        #[arg(long = "client-id")]
        client_id: String,
        /// Human-facing label
        #[arg(long)]
        label: String,
        /// Team recorded as this machine's OWNER. Not its reach.
        #[arg(long = "owner-team")]
        owner_team: Option<String>,
        /// Team to enroll in, as `<ref>` or `<ref>:<role>` (`member` by default, and the
        /// highest a machine may hold — `maintainer`/`owner` are refused).
        /// Repeatable. Reach is plural and never inferred from --owner-team.
        #[arg(long = "team")]
        teams: Vec<String>,
        /// Cogmap to grant, as `<ref>` or `<ref>:ro` (defaults to read+write). Repeatable.
        #[arg(long = "cogmap")]
        cogmaps: Vec<String>,
    },
    /// Point a fresh client id at an existing agent profile, preserving its authorship
    /// history. Revokes the old client unless --no-revoke-old.
    Rebind {
        /// The machine client being rotated away from (its `id`, from `list`)
        from: String,
        /// The new IdP client id
        #[arg(long = "client-id")]
        client_id: String,
        /// Label for the new registration
        #[arg(long)]
        label: String,
        /// Leave both credentials live for an overlap window
        #[arg(long = "no-revoke-old")]
        no_revoke_old: bool,
    },
    /// Issue a temper-minted machine credential (client_credentials on temper's own AS).
    /// temper mints the client id and a secret; the secret is printed once.
    Issue {
        /// Human-facing label
        #[arg(long)]
        label: String,
        /// Team recorded as this machine's OWNER. Not its reach.
        #[arg(long = "owner-team")]
        owner_team: Option<String>,
        /// Team to enroll in, as `<ref>` or `<ref>:<role>` (`member` by default, and the highest
        /// a machine may hold — `maintainer`/`owner` are refused). Repeatable.
        #[arg(long = "team")]
        teams: Vec<String>,
        /// Cogmap to grant, as `<ref>` or `<ref>:ro` (defaults to read+write). Repeatable.
        #[arg(long = "cogmap")]
        cogmaps: Vec<String>,
    },
    /// Rotate a temper-issued secret. The previous secret stays valid for a grace window.
    RotateSecret {
        /// The machine client to rotate (its `id`, from `list`)
        id: String,
        /// Seconds the previous secret stays valid after rotation (default 86400 = 24h).
        #[arg(long = "grace", default_value_t = 86_400)]
        grace_seconds: i64,
    },
    /// List registered machine clients
    List {
        /// Include revoked clients
        #[arg(long = "include-revoked")]
        include_revoked: bool,
    },
    /// Show one machine client
    Show { id: String },
    /// Revoke a machine client. Denies authentication; grants and memberships survive.
    Revoke { id: String },
}

#[derive(Debug, clap::Subcommand)]
pub enum AdminTeamAction {
    /// Set, change or clear a team's auto-join role
    ///
    /// With a role set, every approved person (never a machine) is enrolled at it and reads
    /// everything attached to the team and its ancestors (listed in the output). Existing
    /// memberships are never changed. Refused on temper-system, the gating team and personal teams.
    AutoJoin {
        /// Team slug (optionally `+`-prefixed) or UUID
        team: String,
        /// member | watcher | none (none clears it)
        role: String,
    },
}

#[derive(Debug, clap::Subcommand)]
pub enum AdminSlackAction {
    /// Disconnect a Slack principal from its temper profile. Idempotent.
    Disconnect { principal: String },
    /// Retire vaulted Slack grants after the identity provider they came from is replaced.
    ///
    /// Each refresh token last sealed before --sealed-before is revoked at --revoke-url under
    /// --client-id, then its vault row is deleted. The Slack identity links are kept, so each
    /// person stays linked and authorizes again on their next mention. --revoke-url must be one of
    /// the endpoints the operator approved in the server's SLACK_VAULT_RETIRE_REVOKE_URLS; any
    /// other is refused, on a dry run too, with nothing sent or recorded. A dry run unless
    /// --execute is given: it prints the counts and changes nothing. An executed run records the
    /// endpoint, client id and cutoff on the admin ledger before it sends any token. A revocation
    /// the endpoint does not answer with success keeps its grant, and a run stops starting
    /// revocations before the request time limit, so running again finishes the job. A success
    /// answer is all the run can see: an endpoint that did not issue a token may answer success for
    /// it too, and the grant is then deleted while its token stays live. Name only the provider
    /// that issued the grants. Never prints a token.
    RetireVault {
        /// The identity provider's revocation endpoint, exactly as the server's
        /// SLACK_VAULT_RETIRE_REVOKE_URLS spells it. Redirects are not followed, and an HTML page
        /// in answer is a failed revocation.
        #[arg(long)]
        revoke_url: String,
        /// The client id the tokens were issued to.
        #[arg(long)]
        client_id: String,
        /// RFC 3339 cutoff, no later than now: only grants last sealed before it are retired.
        #[arg(long)]
        sealed_before: chrono::DateTime<chrono::Utc>,
        /// Revoke and delete. Without it, nothing changes.
        #[arg(long)]
        execute: bool,
    },
}

#[derive(Debug, clap::Subcommand)]
pub enum AdminConnectionAction {
    /// Provision a connection: creates its profile, its `<handle>@webhook` emitter entity, and
    /// the context that homes it. Born `needs_credential` — attach the credential separately.
    ///
    /// Declaring the reach is not overhead, it IS the declaration. A connector is a reach
    /// declaration: you cannot have 50 teams with 50 distinct reaches and fewer than 50
    /// declarations. Silence must never encode absence of capability — and never excess of it.
    Provision {
        /// The remote system: `github` | `linear`
        #[arg(long)]
        provider: String,
        /// Human-facing name. The addressable slug is derived from it.
        #[arg(long)]
        name: String,
        /// Team recorded as this connection's OWNER. Not its reach. Omitting it means teamless,
        /// which is admin-only and fails closed.
        #[arg(long = "owner-team")]
        owner_team: Option<String>,
        /// The grain the credential is scoped at, in the PROVIDER's terms:
        /// `org` | `workspace` | `installation` | `repo-set` | `project`.
        #[arg(long)]
        reach: Option<String>,
        /// What the credential can ACTUALLY see, in provider terms (e.g. `acme/temper`).
        #[arg(long)]
        covers: Option<String>,
    },
    /// List connections
    List {
        /// Include revoked connections
        #[arg(long = "include-revoked")]
        include_revoked: bool,
    },
    /// Show one connection
    Show { id: String },
    /// Attach the credential. This is what flips `needs_credential` off — the state is derived
    /// from the column being non-NULL, never from a status flag.
    ///
    /// No secret is stored: `--broker` names the implementation behind the seam and `--connector`
    /// identifies a connector THAT BROKER holds the secret for. The connector id lives on the row,
    /// per instance — which is what lets a self-hosted operator use their own connectors.
    AttachCredential {
        id: String,
        /// The implementation behind the broker seam, e.g. `vercel-connect`. Never a connector id.
        #[arg(long)]
        broker: String,
        /// The broker's identifier for this connector.
        #[arg(long)]
        connector: String,
        /// The specific installation, where the provider has that concept (a GitHub App
        /// installation).
        #[arg(long)]
        installation: Option<String>,
    },
    /// Register the remote event types this connection receives. Non-empty ⇒ LEDGER-CAPABLE:
    /// events land, facts accrue.
    ///
    /// Replaces the registered set wholesale — it mirrors what the remote is actually configured
    /// to send, and a merge would let a stale entry outlive the webhook it names.
    SetWebhooks {
        id: String,
        /// A remote event type, e.g. `pull_request`. Repeatable.
        #[arg(long = "event", required = true)]
        events: Vec<String>,
    },
    /// Declare the read-only remote tools. Non-empty ⇒ REACH-CAPABLE: agents can read the remote
    /// back, so judgment becomes possible.
    ///
    /// Not decorative — the manifest is the evidence the provider is admissible at all. An empty
    /// manifest means judgment is IMPOSSIBLE, not merely unconfigured.
    SetTools {
        id: String,
        /// A read-only remote tool name. Repeatable.
        #[arg(long = "tool", required = true)]
        tools: Vec<String>,
    },
    /// Revoke a connection. Its profile, emitter entity, and home context survive — events
    /// already attributed to the emitter must keep resolving.
    Revoke { id: String },
    /// Grant a TEAM read-reach on this connection. Owning a connection is NOT reaching it — this
    /// writes an access grant so the team's members inherit read on what the connection receives.
    /// Reach is read-only; it confers no write.
    GrantReach {
        /// The connection id (a bare UUID, as printed by `connection list`/`show`).
        id: String,
        /// The team receiving read-reach: a slug, a decorated `slug-<uuid>` ref, or a team UUID.
        #[arg(long)]
        team: String,
        /// Affirm that binding this connection's coarse remote reach to the team is intentional —
        /// REQUIRED when the connection declares a reach; the value is the stated reason. Granting
        /// without it FAILS rather than proceeding silently. It records the intent for review; it
        /// does NOT make the connection's coarse remote reach any narrower.
        #[arg(long)]
        affirm_reach: Option<String>,
    },
    /// Revoke a team's read-reach on this connection. Idempotent — an absent grant is a no-op.
    RevokeReach {
        /// The connection id (a bare UUID, as printed by `connection list`/`show`).
        id: String,
        /// The team whose read-reach is revoked: a slug, a decorated `slug-<uuid>` ref, or a UUID.
        #[arg(long)]
        team: String,
    },
}

/// Subcommands for `temper admin subscription`.
#[derive(Subcommand)]
pub enum AdminSubscriptionAction {
    /// Create a subscription. The authz gate (authoring-team manage-capable, a reach grant
    /// held on the connection, and authorship of a context or map subscriber) runs server-side.
    Create {
        /// The subscriber kind: `kb_contexts` | `kb_cogmaps` | `kb_teams`.
        #[arg(long = "subscriber-table")]
        subscriber_table: String,
        /// The subscriber row id (UUID).
        #[arg(long = "subscriber-id")]
        subscriber_id: String,
        /// The team whose manage-capable role authorizes this subscription (UUID). For
        /// `kb_teams` subscribers, this must equal `--subscriber-id`.
        #[arg(long = "authoring-team-id")]
        authoring_team_id: String,
        /// The connection id (UUID).
        #[arg(long = "connection-id")]
        connection_id: String,
        /// The selector: a JSON string, or `@file.json` to read from a file. The shape is the
        /// `SubscriptionSelector` enum (`{"kind": "git_hub_repository", "repo": "acme/temper", ...}`).
        #[arg(long)]
        selector: String,
    },
    /// List subscriptions visible to the caller.
    List {
        /// Include revoked subscriptions.
        #[arg(long = "include-revoked")]
        include_revoked: bool,
        /// Optional: filter to subscriptions against this connection (UUID).
        #[arg(long = "connection-id")]
        connection_id: Option<String>,
    },
    /// Show one subscription.
    Show { id: String },
    /// Revoke a subscription. Rows are never deleted — a revoked subscription stops matching
    /// but stays resolvable for the delivery row's research-corpus property.
    Revoke { id: String },
}

#[derive(Subcommand)]
#[expect(
    clippy::large_enum_variant,
    reason = "clap requires the ~14 Provision flags inline on the variant; boxing is incompatible with the derive"
)]
pub enum AdminSamlAction {
    /// Generate the AS signing key + reconcile secret and emit the env bundle + kb_saml_idp SQL.
    ///
    /// Interactive by default; pass --no-interactive with the flags below for scripted runs.
    /// Emits to stdout unless --env-out / --sql-out are given; --apply runs the SQL via psql.
    Provision {
        #[arg(long)]
        no_interactive: bool,
        #[arg(long)]
        instance_url: Option<String>,
        /// The API's own origin, which the AS calls for reconcile and principal resolve. Give it
        /// whenever the website answers at --instance-url, because the website does not forward
        /// those calls (defaults to --instance-url).
        #[arg(long)]
        api_origin: Option<String>,
        #[arg(long)]
        idp_key: Option<String>,
        /// Path to the IdP signing certificate (PEM).
        #[arg(long)]
        idp_cert_file: Option<String>,
        #[arg(long)]
        idp_sso_url: Option<String>,
        #[arg(long)]
        idp_entity_id: Option<String>,
        #[arg(
            long,
            default_value = "urn:oasis:names:tc:SAML:2.0:nameid-format:persistent"
        )]
        nameid_format: String,
        #[arg(long, default_value = "email")]
        email_attr: String,
        #[arg(long, default_value = "uid")]
        stable_id_attr: String,
        /// Assertion attribute carrying the group list (omit for authn-only).
        #[arg(long)]
        groups_attr: Option<String>,
        /// Override the signing key id (default `as-<YYYY-MM>`).
        #[arg(long)]
        kid: Option<String>,
        /// Repeatable `client_id=redirect_uri` for AS_CLIENTS (e.g. `temper-cli=https://host/api/auth/cli-callback`).
        #[arg(long = "client")]
        clients: Vec<String>,
        /// Write the env bundle here instead of stdout (chmod 0600 — contains the private key).
        #[arg(long)]
        env_out: Option<String>,
        /// Write the SQL here instead of stdout.
        #[arg(long)]
        sql_out: Option<String>,
        /// Run the kb_saml_idp SQL against $DATABASE_URL via psql (default: emit only).
        #[arg(long)]
        apply: bool,
    },
    /// Map an IdP group to a role on a team (a system admin's act, recorded on the admin ledger).
    ///
    /// At each login the IdP reconcile gives everyone the IdP puts in `group` that role on the
    /// team. Onto temper-system or the gating team only `watcher` is accepted; a higher role there
    /// is added directly by a system admin (`temper team add-member`). Elsewhere the ceiling is
    /// `maintainer`: an `owner` role, or an owner, maintainer or member role onto a team with the
    /// gating team or an auto-join team beneath it, is refused unless `--confirm-elevated` is
    /// passed. A watcher mapping never is.
    MapGroup {
        #[arg(long)]
        idp_key: String,
        /// The IdP-asserted group value. Required unless `--from-seen`.
        #[arg(required_unless_present = "from_seen")]
        group: Option<String>,
        /// Team to map into: a slug (optionally `+`-prefixed) or a UUID. Required unless `--from-seen`.
        #[arg(required_unless_present = "from_seen")]
        team: Option<String>,
        /// owner, maintainer, member or watcher. `owner` needs `--confirm-elevated`.
        #[arg(long, default_value = "member")]
        role: String,
        /// Confirm a mapping above the ceiling: an `owner` role, or an authoring role onto a team
        /// with a pool beneath it. It does not lift the watcher-only rule on temper-system or the
        /// gating team. Ignored otherwise.
        #[arg(long)]
        confirm_elevated: bool,
        /// Instead of creating a mapping, list groups the IdP has actually asserted
        /// (reads kb_saml_seen_groups via psql; needs DATABASE_URL).
        #[arg(long)]
        from_seen: bool,
        /// Retired: map-group no longer renders SQL; it writes through the admin API. Refused
        /// with a message saying so.
        #[arg(long, hide = true)]
        apply: bool,
    },
    /// Remove an IdP group's mapping onto a team (a system admin's act, recorded on the admin
    /// ledger). Memberships the mapping already conferred are left in place: the IdP reconcile
    /// removes those no remaining mapping confers, at each member's next login.
    UnmapGroup {
        #[arg(long)]
        idp_key: String,
        /// The group value, exactly as the mapping holds it.
        group: String,
        /// The mapping's team: a slug (optionally `+`-prefixed) or a UUID.
        team: String,
    },
    /// Verify a provisioned instance: AS metadata reachable, caller is a system admin
    /// (governance grant + approved standing), and — with --db — one active kb_saml_idp row.
    Verify {
        /// Instance base URL to probe (e.g. <https://temper.acme.com>).
        #[arg(long)]
        instance_url: String,
        /// Also check kb_saml_idp via psql (needs DATABASE_URL).
        #[arg(long)]
        db: bool,
    },
}

#[derive(Subcommand)]
pub enum AdminOidcAction {
    /// List the OIDC sign-in connectors. At most one is active.
    List,
    /// Create or replace a connector. Every value is written as given. The upstream client secret
    /// is not an argument: it is set in the deployment's environment.
    Set {
        /// The connector's key: lowercase letters, digits and hyphens.
        connector_key: String,
        /// The upstream issuer, exactly as its id_tokens carry `iss` (trailing slash included).
        #[arg(long)]
        issuer: String,
        /// The client id this instance presents to the upstream.
        #[arg(long)]
        client_id: String,
        /// The provider tag the connector's subjects resolve under. Must equal the deployment's
        /// AUTH_PROVIDER_NAME.
        #[arg(long)]
        provider_tag: String,
        /// A `sub` prefix whose upstream `email_verified: true` is believed (repeatable). None
        /// given believes no upstream email assertion.
        #[arg(long = "verified-email-prefix")]
        verified_email_prefixes: Vec<String>,
        /// Make this the active connector. Without it the connector is written inactive: editing
        /// a staged connector never activates it by omission, and editing the active connector
        /// without `--active` deactivates it.
        #[arg(long)]
        active: bool,
    },
    /// Remove a connector.
    Remove {
        /// The connector's key.
        connector_key: String,
    },
    /// Print every non-secret setting for an instance on temper's own authorization server with
    /// an OpenID Connect upstream, derived from one base URL and the API's own origin: the
    /// connector row, to be written before the API is promoted, then the API, UI and steward
    /// projects. Secrets are listed by name only. Refuses, naming the setting, a set the
    /// deployment would refuse. Needs no sign-in and changes nothing. Prints `NAME=value` text
    /// whatever `--format` says.
    RenderEnv {
        #[command(flatten)]
        args: Box<AdminOidcRenderEnvArgs>,
    },
}

/// `temper admin oidc render-env`. No argument takes a secret.
#[derive(clap::Args, Debug, Clone)]
pub struct AdminOidcRenderEnvArgs {
    /// The instance's issuer, exactly as its tokens will carry `iss` (a trailing slash is kept).
    #[arg(long)]
    pub base_url: String,
    /// The API's own origin, which INTERNAL_RESOLVE_URL is built on. When the website answers at
    /// the base URL this is a different host: the value of the website's API_BASE_URL.
    #[arg(long)]
    pub api_origin: String,
    /// The UI's origin, when it is not the base URL (no trailing slash).
    #[arg(long)]
    pub app_url: Option<String>,
    /// AUTH_PROVIDER_NAME, the provider tag every human subject resolves under. The connector's
    /// provider tag is set to it.
    #[arg(long)]
    pub provider_name: Option<String>,
    /// The CLI's hosted client id.
    #[arg(long)]
    pub cli_client_id: String,
    /// The UI's client id (OIDC_CLIENT_ID).
    #[arg(long)]
    pub ui_client_id: String,
    /// MCP_CLIENT_ID.
    #[arg(long)]
    pub mcp_client_id: String,
    /// A redirect the MCP client id may use (repeatable): each loopback path and remote callback.
    #[arg(long = "mcp-redirect")]
    pub mcp_redirects: Vec<String>,
    /// SLACK_LINK_CLIENT_ID. Must differ from the UI's client id.
    #[arg(long)]
    pub slack_link_client_id: Option<String>,
    /// The desktop app's client id.
    #[arg(long)]
    pub desktop_client_id: Option<String>,
    /// A further AS_CLIENTS entry, `client_id=redirect_uri` (repeatable).
    #[arg(long = "client")]
    pub clients: Vec<String>,
    /// A per-client lifetime, `client_id:field=seconds` (repeatable), where field is
    /// access_ttl_seconds, refresh_ttl_seconds or refresh_chain_max_seconds.
    #[arg(long = "lifetime")]
    pub lifetimes: Vec<String>,
    /// A further post-logout address, `client_id=address` (repeatable). The UI's own, its
    /// APP_URL, is always registered.
    #[arg(long = "post-logout")]
    pub post_logout: Vec<String>,
    /// AS_ACCESS_TTL_SECONDS.
    #[arg(long, default_value_t = 900)]
    pub access_ttl: u64,
    /// AS_REFRESH_TTL_SECONDS.
    #[arg(long, default_value_t = 2_592_000)]
    pub refresh_ttl: u64,
    /// AS_REFRESH_CHAIN_MAX_SECONDS.
    #[arg(long, default_value_t = 7_776_000)]
    pub refresh_chain_max: u64,
    /// AS_REFRESH_REPLAY_GRACE_SECONDS.
    #[arg(long, default_value_t = 10)]
    pub refresh_replay_grace: u64,
    /// MCP_AUDIENCE, to render it. Omitted, the present value is kept.
    #[arg(long)]
    pub mcp_audience: Option<String>,
    /// An issuer this instance no longer trusts (repeatable), rendered as AUTH_RETIRED_ISSUERS.
    #[arg(long = "retired-issuer")]
    pub retired_issuers: Vec<String>,
    /// The connector's key.
    #[arg(long)]
    pub connector_key: String,
    /// The upstream issuer, exactly as its id_tokens carry `iss`.
    #[arg(long)]
    pub upstream_issuer: String,
    /// The client id this instance presents to the upstream.
    #[arg(long)]
    pub upstream_client_id: String,
    /// A `sub` prefix whose upstream `email_verified: true` is believed (repeatable).
    #[arg(long = "verified-email-prefix")]
    pub verified_email_prefixes: Vec<String>,
}

#[derive(Subcommand)]
pub enum AdminProfilesAction {
    /// List the operator directory. The default filter is `needs-access` — every
    /// non-approved admission state INCLUDING no standing row, i.e. the work queue
    /// of principals who lack access
    List {
        /// Filter by admission state: denied|requested|approved|revoked|deactivated|needs-access|all.
        /// Default `needs-access`; a principal with no standing row renders `denied`
        #[arg(long)]
        standing: Option<String>,
        /// Literal case-insensitive substring over verified emails (`%`, `_` and `\` have
        /// no wildcard meaning). Rows carry `matched_email` — why this person was enumerated
        #[arg(long)]
        email_contains: Option<String>,
        /// Restrict to members of this team (slug or UUID)
        #[arg(long)]
        team: Option<String>,
        /// Page size (server clamps: default 50, max 200)
        #[arg(long)]
        limit: Option<i64>,
        /// Page offset (server clamps: floor 0, cap 10000)
        #[arg(long)]
        offset: Option<i64>,
    },
    /// Show one principal's state card — by UUID, or by exact verified email.
    /// The card names the existing enablement commands; it never carries
    /// invitation tokens
    Show {
        /// Profile ID (UUID). Omit when resolving --email instead
        profile: Option<String>,
        /// Exact verified email — the server resolves it to the single matching card.
        /// Zero matches → not found; two or more profiles verified-own the address →
        /// not found, with the collision named. The substring filter never resolves
        #[arg(long, conflicts_with = "profile")]
        email: Option<String>,
    },
}

#[derive(Subcommand)]
pub enum AdminRequestsAction {
    /// List pending join requests for the gating team
    List,
    /// Approve or reject a join request
    Review {
        /// Join request ID (UUID)
        id: String,
        /// Approve the request
        #[arg(long, conflicts_with = "reject")]
        approve: bool,
        /// Reject the request
        #[arg(long)]
        reject: bool,
        /// Optional decision note
        #[arg(long)]
        note: Option<String>,
    },
}

/// The reconsideration inbox (spec D15). A revoked principal files one with
/// `temper auth request-review`; until now nothing could read or close it.
///
/// There is no `approve`/`reject` here on purpose. Closing records that a reconsideration was
/// handled and grants nothing — readmitting someone is `temper admin access approve`, a separate
/// act on the standing log, so that filing away the request to undo a revocation can never itself
/// undo it.
#[derive(Subcommand)]
pub enum AdminReviewsAction {
    /// List undecided reconsideration requests, oldest first
    List,
    /// Record that a reconsideration was handled (grants nothing)
    Close {
        /// Review request ID (UUID)
        id: String,
        /// Optional decision note, recorded against the review
        #[arg(long)]
        note: Option<String>,
    },
}

/// The admin standing acts (Task 13). `approve` admits a principal directly (a machine, or a
/// reinstatement) — reviewing a join *request* is `admin requests review` instead.
#[derive(Subcommand)]
pub enum AdminAccessAction {
    /// Admit a principal directly (legal from denied, revoked, or requested)
    Approve {
        /// Profile ID (UUID) to approve
        profile: String,
    },
    /// Revoke a principal's admission (legal only from approved)
    Revoke {
        /// Profile ID (UUID) to revoke
        profile: String,
        /// Why — recorded on the ledger; a later review's reviewer needs it
        #[arg(long)]
        reason: String,
    },
    /// Deactivate a principal (legal from any live state)
    Deactivate {
        /// Profile ID (UUID) to deactivate
        profile: String,
    },
    /// Reactivate a deactivated principal, restoring its prior standing
    Reactivate {
        /// Profile ID (UUID) to reactivate
        profile: String,
    },
    /// Converge every auto-join team's roster to the standing-approved humans (never machines)
    ///
    /// Repairs an instance that drifted while enrollment lived only on the request-review
    /// door: profiles approved out-of-band were absent from the `everyone` pool. Prints the
    /// outcome in the output format: the (team, profile) pairs it added, empty on a converged
    /// instance. Approved machine principals enroll like any other profile, so on a
    /// drifted instance a reconcile widens machine read reach — the report is the review
    /// artifact. On a team that also carries a SAML group mapping, the native rows this
    /// writes pre-empt later IdP role assertions for that pair (native-wins-skip); the verb
    /// warns when its report touches such teams.
    ReconcileAutoJoin,
}

#[derive(Subcommand)]
pub enum CogmapCmd {
    /// List the cognitive maps you can see — each with its ref, held-by scope, region/resource
    /// counts, and charter statement (what the map is for). Filter by name and/or team.
    List {
        /// Filter to maps whose name contains this substring (case-insensitive).
        #[arg(long)]
        name_contains: Option<String>,
        /// Filter to maps held by this team: a slug (optionally `+`-prefixed), a decorated
        /// `slug-<uuid>` ref, or a team UUID.
        #[arg(long)]
        team: Option<String>,
    },
    /// Orient on one cognitive map: its charter (what it's for) and the resources it's built on
    /// (its foundational homed set, with the telos flagged).
    Show {
        /// The cognitive map, by ref (UUID or `slug-<uuid>`).
        cogmap: String,
    },
    /// Reconcile a cognitive map's content to a committed manifest.
    ///
    /// Reads the authored manifest, embeds each entry client-side, and PUTs a pre-embedded
    /// desired-state request to `/api/cognitive-maps/{id}` (idempotent).
    Reconcile {
        /// Cognitive-map ref: a UUID or the decorated `slug-<uuid>` form
        r#ref: String,
        /// Path to the committed manifest (YAML)
        #[arg(long)]
        manifest: String,
        /// Per-act authorship + invocation-correlation flags.
        #[command(flatten)]
        act: ActArgs,
    },
    /// Genesis (create) a new cognitive map from a committed manifest.
    ///
    /// Reads the authored genesis manifest (name, telos title, optional ids + telos charter),
    /// embeds the charter client-side, and POSTs to `/api/cognitive-maps` (open to any authenticated
    /// profile; idempotent). Manifest/`--id` ids are honored only for a system-admin — a non-admin
    /// always receives a server-minted id.
    Create {
        /// Path to the genesis manifest (YAML)
        #[arg(long)]
        manifest: String,
        /// Override the manifest's cogmap name
        #[arg(long)]
        name: Option<String>,
        /// Override the manifest's cogmap id (a UUID or the decorated `slug-<uuid>` form)
        #[arg(long)]
        id: Option<String>,
    },
    /// Read a cognitive map's materialized regions (surface tier), wrapped in an envelope —
    /// `regions` plus `population`, `emptiness` and `materialized_at`. When `regions` is empty,
    /// read `emptiness` rather than guessing: `never_clustered` (run `cogmap materialize`),
    /// `nothing_visible` (materialized, but it formed no regions, or none of them holds a member
    /// you can read — one answer for both, so this is not by itself a permissions problem),
    /// `lens_narrowed` (your `--lens` excluded all `population` regions you can see), or
    /// `unreadable_or_absent`.
    Shape {
        /// The cognitive map, by ref (UUID or `slug-<uuid>`).
        cogmap: String,
        /// Optional lens ref to filter regions.
        #[arg(long)]
        lens: Option<String>,
    },
    /// Read a cognitive map's per-region analytics metrics.
    RegionMetrics {
        /// The cognitive map, by ref (UUID or `slug-<uuid>`).
        cogmap: String,
        /// Optional lens ref to filter regions.
        #[arg(long)]
        lens: Option<String>,
    },
    /// Read a cognitive map's map-level analytics (telos, staleness, regulation).
    Analytics {
        /// The cognitive map, by ref (UUID or `slug-<uuid>`).
        cogmap: String,
    },
    /// Re-materialize a cognitive map's regions when its event delta clears the threshold.
    ///
    /// Regions only exist *after* a materialize. A map below the threshold is a no-op
    /// (`materialized: false`), not an error.
    Materialize {
        /// The cognitive map, by ref (UUID or `slug-<uuid>`).
        cogmap: String,
        /// Minimum unmaterialized-event count required to trigger. Server default when omitted.
        #[arg(long)]
        threshold: Option<i64>,
    },
    /// Read a map's formation delta since its last materialize — the read peer of
    /// `cogmap materialize`: how many formation events are pending, and whether the
    /// threshold clears. 404 when the map is absent or unreadable (uniform — no oracle).
    MaterializeDelta {
        /// The cognitive map, by ref (UUID or `slug-<uuid>`).
        cogmap: String,
        /// Threshold to gate the delta against. Server default when omitted.
        #[arg(long)]
        threshold: Option<i64>,
    },
    /// Bind a cognitive map to a team. Requires system-admin, OR that you manage the team
    /// (owner/maintainer) AND administer the map (hold a grant on it). Widens the map's reach to
    /// the team's shared resources.
    Bind {
        /// Cognitive-map ref: a UUID or the decorated `slug-<uuid>` form.
        r#ref: String,
        /// Team to bind to: a team slug (optionally `+`-prefixed) or a team UUID.
        team: String,
    },
    /// Unbind a cognitive map from a team (same authority as bind).
    Unbind {
        /// Cognitive-map ref: a UUID or the decorated `slug-<uuid>` form.
        r#ref: String,
        /// Team to unbind: a team slug (optionally `+`-prefixed) or a team UUID.
        team: String,
    },
    /// Grant a capability on a cognitive map (admin or a can_grant holder). Post-Q-A, authoring a
    /// map requires an explicit write grant, not team membership.
    Grant {
        /// Cognitive-map ref: a UUID or the decorated `slug-<uuid>` form.
        r#ref: String,
        /// Grant to this profile (UUID). Mutually exclusive with `--to-team`.
        #[arg(long = "to-profile")]
        to_profile: Option<uuid::Uuid>,
        /// Grant to this team: a team slug (optionally `+`-prefixed), a decorated
        /// `slug-<uuid>` ref, or a team UUID. Mutually exclusive with `--to-profile`.
        #[arg(long = "to-team")]
        to_team: Option<String>,
        /// Grant read.
        #[arg(long)]
        read: bool,
        /// Grant write (implies read).
        #[arg(long)]
        write: bool,
        /// Grant delegated-grant authority (implies read).
        #[arg(long)]
        grant: bool,
    },
    /// Revoke a capability grant on a cognitive map (admin or a can_grant holder).
    Revoke {
        /// Cognitive-map ref: a UUID or the decorated `slug-<uuid>` form.
        r#ref: String,
        /// Revoke this profile's grant (UUID). Mutually exclusive with `--from-team`.
        #[arg(long = "from-profile")]
        from_profile: Option<uuid::Uuid>,
        /// Revoke this team's grant: a team slug (optionally `+`-prefixed), a decorated
        /// `slug-<uuid>` ref, or a team UUID. Mutually exclusive with `--from-profile`.
        #[arg(long = "from-team")]
        from_team: Option<String>,
    },
}

/// CLI-local enum mirroring `Disposition` for clap `value_enum` parsing.
///
/// Kept in `cli.rs` (not `temper-core`) to avoid adding a `clap` dependency to
/// `temper-core`. Maps to `temper_core::types::invocation::Disposition` via the
/// exhaustive `to_core` method.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum DispositionArg {
    Completed,
    Failed,
    Abandoned,
}

impl DispositionArg {
    /// Exhaustive map to the temper-core terminal disposition.
    pub fn to_core(self) -> temper_core::types::invocation::Disposition {
        use temper_core::types::invocation::Disposition;
        match self {
            DispositionArg::Completed => Disposition::Completed,
            DispositionArg::Failed => Disposition::Failed,
            DispositionArg::Abandoned => Disposition::Abandoned,
        }
    }
}

#[derive(Subcommand)]
pub enum InvocationCmd {
    /// Open an agent-invocation envelope. The server mints the id and returns it.
    Open {
        /// The originating cognitive map, by ref (UUID or `slug-<uuid>`).
        #[arg(long)]
        cogmap: String,
        /// Optional delegating-parent cogmap ref; omit when not spawned beneath another.
        #[arg(long)]
        parent: Option<String>,
        /// Free-form trigger label (e.g. `manual`, `delegated`, `scheduled`).
        #[arg(long = "trigger-kind")]
        trigger_kind: String,
    },
    /// Close an open envelope with a terminal disposition and optional outcome.
    Close {
        /// The invocation to close, by ref (the UUID returned by `open`).
        invocation: String,
        /// Terminal disposition: completed | failed | abandoned.
        #[arg(
            long,
            value_enum,
            long_help = "Terminal disposition for the invocation.\n\n\
                         completed  — the run achieved its purpose\n\
                         failed     — the run errored or produced an unusable result\n\
                         abandoned  — the run was cancelled, aborted, or superseded\n\n\
                         There is no `cancelled` value: use `abandoned`."
        )]
        disposition: DispositionArg,
        /// Opaque, agent-defined terminal outcome as a JSON value; omit for none.
        #[arg(long)]
        outcome: Option<String>,
    },
    /// Read one envelope plus its acts by ref.
    Show {
        /// The invocation to read, by ref (UUID or `slug-<uuid>`).
        invocation: String,
    },
    /// List envelopes, optionally narrowed by originating cogmap and/or status.
    List {
        /// Optional originating cogmap ref to filter by; omit for all maps.
        #[arg(long)]
        cogmap: Option<String>,
        /// Optional lifecycle status filter: open | completed | failed | abandoned.
        #[arg(long)]
        status: Option<String>,
    },
}

/// `temper profile` — the caller's own profile.
#[derive(Debug, clap::Subcommand)]
pub enum ProfileAction {
    /// Show your profile, with its access entitlements.
    ///
    /// Wraps `GET /api/profile`.
    Show,
    /// Update your display name and/or preferences.
    ///
    /// Wraps `PATCH /api/profile`. Only the fields you pass change.
    Update {
        /// The display name others see
        #[arg(long = "display-name")]
        display_name: Option<String>,
        /// Your preferences, as a JSON object (replaces the stored preferences)
        #[arg(long)]
        preferences: Option<String>,
    },
    /// List the identities linked to your profile (each login provider and address).
    ///
    /// Wraps `GET /api/profile/auth-links`.
    AuthLinks,
}

/// `temper auditor` — the citation-audit worker's doors.
#[derive(Debug, clap::Subcommand)]
pub enum AuditorCmd {
    /// Claim a batch of auditor jobs for one tick.
    ///
    /// Wraps `POST /api/auditor/dispatch`. Claims are real: a claimed job is yours until you
    /// complete it or it times out.
    Dispatch {
        /// Max jobs to claim (the server clamps; omit for its default)
        #[arg(long)]
        cap: Option<i64>,
        /// A per-tick correlation id, stamped onto every claimed job and echoed back
        #[arg(long = "correlation-id")]
        correlation_id: Option<uuid::Uuid>,
    },
    /// Complete your in-flight audit job on a cognitive map. Carries no outcome: the verdicts
    /// live in the audit trail the session wrote.
    ///
    /// Wraps `POST /api/auditor/{cogmap}/complete`.
    Complete {
        /// Cognitive-map ref: a UUID or the decorated `slug-<uuid>` form
        cogmap: String,
    },
    /// Survey audit coverage across the findings you can read.
    ///
    /// Wraps `GET /api/auditor/sweep`.
    Sweep {
        /// Max findings to report (the server clamps; omit for its default)
        #[arg(long)]
        cap: Option<i64>,
    },
}

#[derive(Subcommand)]
pub enum StewardCmd {
    /// Read a team-self-cognition cogmap's ingest delta since its watermark, and whether it clears
    /// the threshold (i.e. the steward should run).
    Delta {
        /// The team-self-cognition cogmap, by ref (UUID or `slug-<uuid>`).
        cogmap: String,
        /// Ingest threshold to gate on; omit for the server default.
        #[arg(long)]
        threshold: Option<i64>,
    },
    /// Record a completed run's cursors: how far it read, and what shape its scope had.
    ///
    /// Both are optional. Omitting the event leaves the watermark where it is — the correct
    /// invocation for a run that fired on a moved boundary with an empty event window, which has no
    /// event id to advance to and must still be able to record its boundary.
    AdvanceWatermark {
        /// The team-self-cognition cogmap, by ref (UUID or `slug-<uuid>`).
        cogmap: String,
        /// The `kb_events.id` (UUID) to advance the watermark to — the delta's `max_event_id`.
        /// Omit for a boundary-only advance (the delta's `max_event_id` was null).
        event: Option<String>,
        /// The `boundary_fingerprint` from the delta this run processed. Omit only if you have
        /// none: the server then settles the boundary to its shape at write time, which is still a
        /// settle but silently absorbs any boundary change during the run.
        #[arg(long)]
        boundary_fingerprint: Option<String>,
    },
    /// Survey steward drift across the maps you can steward.
    ///
    /// Wraps `GET /api/steward/sweep`.
    Sweep {
        /// Ingest threshold a map's drift is measured against (the server default when unset)
        #[arg(long)]
        threshold: Option<i64>,
    },
    /// List the cognitive maps you may steward.
    ///
    /// Wraps `GET /api/steward/candidates`.
    Candidates,
    /// Claim the drifted maps for one dispatch tick — one job per map, for a worker to tend.
    ///
    /// Wraps `POST /api/steward/dispatch`. Claims are real: a claimed map is not claimed again
    /// until its job completes or times out.
    Dispatch {
        /// Ingest threshold gating which maps count as drifted (the server default when unset)
        #[arg(long)]
        threshold: Option<i64>,
        /// Max maps to claim this tick (the server default when unset)
        #[arg(long)]
        cap: Option<i64>,
        /// A per-tick correlation id, stamped onto every claimed job and echoed back
        #[arg(long = "correlation-id")]
        correlation_id: Option<uuid::Uuid>,
    },
}

#[derive(Subcommand)]
pub enum SkillAction {
    /// Generate skill content (preview to stdout)
    Generate {
        /// Preview the admin-inclusive tree (`skill install --include-admin`'s output) rather
        /// than the default one.
        #[arg(long)]
        include_admin: bool,
    },
    /// Install skill directory and command wrapper
    Install {
        /// Which agent to install for. Determines the default skill directory and command
        /// wrapper location: `agents` writes the vendor-neutral `~/.agents/skills/temper/`
        /// (no command wrapper); `claude` writes to `~/.claude/skills/temper/` +
        /// `~/.claude/commands/temper.md`; `opencode` writes to
        /// `~/.config/opencode/skills/temper/` + `~/.config/opencode/command/temper.md`.
        /// Defaults to `agents`.
        #[arg(long, default_value = "agents")]
        target: SkillTarget,

        /// Override the skill install directory (overrides the target's default)
        #[arg(long)]
        path: Option<String>,

        /// Also install the admin skill set (`admin.md` — the `temper admin` command tree:
        /// system settings, principals, machine clients, connections, subscriptions). A
        /// default install carries none of it; this flag is its only disclosure. A later
        /// default install removes admin files the installer itself shipped (files you have
        /// edited are left alone).
        #[arg(long)]
        include_admin: bool,
    },
    /// Check skill status
    Check {
        /// Which agent to check for. Determines the expected command-wrapper location.
        /// Defaults to `agents`.
        #[arg(long, default_value = "agents")]
        target: SkillTarget,
    },
    /// Emit the MCP (`skills/`) projection into a directory.
    ///
    /// Config-free by construction — unlike `install`, this reads no config and bakes in no
    /// per-user state, which is what makes the emitted tree committable and pinnable by a drift
    /// gate. Writes only the generated files; hand-written siblings in the directory are untouched.
    Emit {
        /// Directory to write the tree into (e.g. `skills/temper-knowledge-base`)
        #[arg(long)]
        path: String,
    },
}

/// The agent target for `skill install`. Each target knows its own default skill directory and
/// command-wrapper location — the install paths are the only thing that differs; the skill content
/// and the wrapper template are shared (opencode reads the same `SKILL.md` + command frontmatter
/// format Claude Code does, via its Claude-Code-compat skill discovery).
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum SkillTarget {
    /// Vendor-neutral `~/.agents` — skill to `~/.agents/skills/temper/`, no command wrapper
    Agents,
    /// Claude Code — skill to `~/.claude/skills/temper/`, wrapper to `~/.claude/commands/temper.md`
    Claude,
    /// opencode — skill to `~/.config/opencode/skills/temper/`, wrapper to `~/.config/opencode/command/temper.md`
    Opencode,
}

#[derive(Subcommand, Debug)]
pub enum MemoryAction {
    /// Report this machine's memory state — works whether or not you have opted in
    Status,
    /// Render the index from Temper and write it
    Emit {
        /// Override the configured index_path — the project-cohort file (for a machine
        /// mid-adoption). A configured shared_index_path has no override; it always emits
        /// where the config says.
        #[arg(long)]
        path: Option<String>,
    },
    /// Move local memory files into Temper, reconciling rather than blind-creating.
    ///
    /// The reconciliation is by `source_file`: a file some memory already names is skipped, which
    /// is what makes re-running safe. It does NOT detect near-duplicates — nothing is compared
    /// against what the target context already holds, so adjudicating overlap is a step to take
    /// before running this, not something the command does for you. Interactive by default, where
    /// it confirms the whole batch once (count, target context, cohort) before the first write;
    /// with no terminal attached it refuses to write unless `--unattended` explicitly authorizes
    /// an unconfirmed run. `--dry-run` is always permitted and writes nothing.
    ///
    /// Titles come from the link text in the hand-written `MEMORY.md`, which is the only place a
    /// human-readable title for each memory exists. A file no link names is skipped, never given
    /// a title invented from its filename.
    Migrate {
        /// Which cohort to migrate, by the files' frontmatter `type` (e.g. `feedback`).
        #[arg(long, default_value = "feedback")]
        cohort: String,
        /// Target context ref. Defaults to the first `shared_contexts` entry for the
        /// cross-project cohort, else the first `project_contexts` entry.
        #[arg(long)]
        context: Option<String>,
        /// Plan and print; write nothing.
        #[arg(long)]
        dry_run: bool,
        /// Authorize a write run with no terminal attached. The batch is written without the
        /// confirmation prompt — the flag is the authorization.
        #[arg(long)]
        unattended: bool,
    },
    /// Copy each curated title out of the hand-written index into the file it names.
    ///
    /// Run this BEFORE letting `emit` take the index over. A memory's human-readable title exists
    /// in exactly one place — the link text in `MEMORY.md` — so the takeover destroys it, and with
    /// it `migrate`'s ability to move the remaining files at all. A title is never invented from a
    /// filename: measured on a real corpus, that loses the hook on nearly half the files.
    ///
    /// Idempotent: a file that already carries a `title:` is skipped, so a second run changes
    /// nothing. Each stamp also pins `metadata.modified` to the file's pre-write mtime, so the
    /// write's own mtime bump cannot re-date a claim nobody re-checked.
    Harvest {
        /// Plan and print; write nothing.
        #[arg(long)]
        dry_run: bool,
        /// Authorize a write run with no terminal attached.
        #[arg(long)]
        unattended: bool,
    },
    /// Check whether the on-disk index matches a fresh render — the LOCAL drift gate.
    ///
    /// The index lives outside the repo (per-machine, in the harness's own config space), so
    /// nothing in git can diff it — this is the command a person or a hook runs instead, gating
    /// on the exit code. Gates every configured index file; exits non-zero when any of them has
    /// drifted from Temper.
    Check {
        /// Override the configured index_path — the project-cohort file. Must match whatever
        /// `emit --path` last wrote, or this checks a different file than the one that was
        /// written.
        #[arg(long)]
        path: Option<String>,
    },
}

#[derive(Subcommand)]
pub enum ConfigAction {
    /// Open config.toml in $EDITOR with validate-then-save semantics
    Edit,
}

#[derive(Subcommand, Debug)]
pub enum BlobAction {
    /// Commit a file's bytes as a blob, homed in a context or cogmap you can author.
    ///
    /// At or under the single-request threshold (BLOB_SINGLE_REQUEST_MAX_BYTES, default
    /// 4 MB — deliberately under the platform's 4.5 MB request cap) this is ONE multipart
    /// call. Beyond it the segmented upload takes over automatically: begin/append/finalize
    /// over chunks of the same size, each segment's identity being the server's own sha256
    /// of the bytes it receives, the whole file's sha256 echoed into finalize as the
    /// integrity check.
    Put {
        /// Path of the file to commit, or `-` for stdin (stdin commits require --filename).
        file: String,
        /// The home anchor: a context ref (`@me/notes`, `+team/shared`), or a bare /
        /// decorated UUID id. A name-based ref is a CONTEXT home by construction; with a
        /// UUID id, --home-table picks (default context).
        #[arg(long)]
        home: String,
        /// Which kind of anchor a UUID --home names (ignored for name-based refs).
        #[arg(long, value_enum, default_value = "context")]
        home_table: CliHomeTable,
        /// The media type to commit under. Guessed from the extension for the six
        /// allowlisted types (png, jpeg, webp, svg, gif, pdf); required when the
        /// extension is unknown and the commit is not the guessed type — the server's
        /// allowlist refusal names the vocabulary if the guessed type is refused.
        #[arg(long)]
        content_type: Option<String>,
        /// The filename the multipart part carries (defaults to the file's basename;
        /// required for stdin).
        #[arg(long)]
        filename: Option<String>,
    },
    /// Read a blob's bytes back, whole, streamed (to --out, or stdout).
    Get {
        /// The blob's id (from `blob list` / a prior put).
        blob: uuid::Uuid,
        /// Write the bytes to this path instead of stdout.
        #[arg(long)]
        out: Option<std::path::PathBuf>,
    },
    /// List the blobs you can read (optionally scoped to one home anchor).
    List {
        /// Optional home scope: a context ref, or a UUID id (with --home-table).
        #[arg(long)]
        home: Option<String>,
        #[arg(long, value_enum, default_value = "context")]
        home_table: CliHomeTable,
    },
    /// Read a staged upload's currently-landed segments — the resume read. A resumed
    /// segmented upload can see where it stopped: which seqs landed, total staged bytes.
    /// 404 means the session is absent or not the caller's (indistinguishable by design).
    Progress {
        /// The upload session id (from `blob put`'s segmented begin, or a prior `blob progress`).
        upload: uuid::Uuid,
    },
    /// Read a blob's live relation edges back — the read peer of `blob relate`.
    Relations {
        /// The blob's id.
        blob: uuid::Uuid,
    },
    /// Relate a blob to a resource (blob-relation peers narrow to resources).
    ///
    /// The edge homes on the blob's home anchor; retraction rides
    /// `temper edge fold <handle>`. Re-asserting the same relation updates its weight
    /// and returns the same handle — a relation neither creates nor removes any other.
    Relate {
        /// The blob's id.
        blob: uuid::Uuid,
        /// The peer: a resource ref (UUID or `slug-<uuid>`).
        #[arg(long)]
        to: String,
        /// The peer's table when --to is a bare id. Only resource peers are accepted —
        /// a cogmap or blob peer is refused (no delete standing resolves over one, so
        /// such an edge would pin its row permanently).
        #[arg(long, value_enum, default_value = "resource")]
        peer_table: CliPeerTable,
        /// Which end the blob occupies. blob-as-source is the `figure_of`-shaped act
        /// (the figure points at what it figures); blob-as-target is the
        /// derivation-source act (resource → blob, the file it was created from).
        #[arg(long, value_enum, default_value = "blob-as-source")]
        direction: CliBlobRelationDirection,
        /// Edge kind (express, contains, leads-to, near)
        #[arg(long, value_enum, default_value = "express")]
        kind: CliEdgeKind,
        /// Edge polarity (forward, inverse)
        #[arg(long, value_enum, default_value = "forward")]
        polarity: CliPolarity,
        /// Human-readable label (e.g. "figure_of", "derivation_source")
        #[arg(long)]
        label: String,
        /// Edge weight
        #[arg(long, default_value = "1.0")]
        weight: f64,
        /// Per-act authorship + invocation-correlation flags.
        #[command(flatten)]
        act: ActArgs,
    },
    /// Delete a blob you hold: release your hold on its bytes.
    ///
    /// Wraps `DELETE /api/blobs/{id}`. The answer's `released` says whether this call released it.
    Delete {
        /// The blob's id (from `blob list` / a prior put).
        blob: uuid::Uuid,
    },
}

/// Which kind of anchor a `--home` UUID names.
#[derive(clap::ValueEnum, Debug, Clone, Copy, PartialEq)]
pub enum CliHomeTable {
    Context,
    Cogmap,
}

impl CliHomeTable {
    /// The wire vocabulary, spelled exactly as the DDL.
    pub fn as_str(self) -> &'static str {
        match self {
            CliHomeTable::Context => "kb_contexts",
            CliHomeTable::Cogmap => "kb_cogmaps",
        }
    }
}

/// The peer endpoint's table for `blob relate`, when `--to` is a bare id.
#[derive(clap::ValueEnum, Debug, Clone, Copy, PartialEq)]
pub enum CliPeerTable {
    Resource,
    Cogmap,
    Blob,
}

impl CliPeerTable {
    /// The wire vocabulary, spelled exactly as the DDL.
    pub fn as_str(self) -> &'static str {
        match self {
            CliPeerTable::Resource => "kb_resources",
            CliPeerTable::Cogmap => "kb_cogmaps",
            CliPeerTable::Blob => "kb_blobs",
        }
    }
}

/// Which end of the asserted edge the blob occupies.
#[derive(clap::ValueEnum, Debug, Clone, Copy, PartialEq)]
pub enum CliBlobRelationDirection {
    BlobAsSource,
    BlobAsTarget,
}

impl From<CliBlobRelationDirection> for temper_core::types::blob::BlobRelationDirection {
    fn from(d: CliBlobRelationDirection) -> Self {
        match d {
            CliBlobRelationDirection::BlobAsSource => {
                temper_core::types::blob::BlobRelationDirection::BlobAsSource
            }
            CliBlobRelationDirection::BlobAsTarget => {
                temper_core::types::blob::BlobRelationDirection::BlobAsTarget
            }
        }
    }
}

#[derive(Subcommand, Debug)]
pub enum EdgeAction {
    /// Assert a new relationship between two resources.
    ///
    /// Sends a `POST /api/relationships` request. Returns a `edge_handle`
    /// that identifies the relationship chain for subsequent retype/reweight/fold.
    ///
    /// The edge is homed in the source's home as it stands when the edge is asserted. A later
    /// move of the source does not move the edge: it stays homed, and in that context's change
    /// feed, where it was asserted.
    Assert {
        /// Source resource ref: a UUID or the decorated `slug-<uuid>` form
        source: String,
        /// Target ref: a resource (UUID or decorated `slug-<uuid>`), or a blob
        /// as `blob:<uuid>` — pointing at a blob you can READ homed the edge in
        /// the source resource's home (the derivation/evidence pointing act).
        target: String,
        /// Edge kind (express, contains, leads-to, near)
        #[arg(long, value_enum)]
        kind: CliEdgeKind,
        /// Edge polarity (forward, inverse)
        #[arg(long, value_enum)]
        polarity: CliPolarity,
        /// Human-readable label for the relationship (e.g. "depends_on")
        #[arg(long)]
        label: String,
        /// Edge weight (default: 1.0)
        #[arg(long, default_value = "1.0")]
        weight: f64,
        /// Per-act authorship + invocation-correlation flags.
        #[command(flatten)]
        act: ActArgs,
    },
    /// Change the kind and polarity of an existing relationship.
    ///
    /// Sends `POST /api/relationships/{edge_handle}/retype`.
    Retype {
        /// Correlation ID of the relationship to retype
        edge_handle: uuid::Uuid,
        /// New edge kind
        #[arg(long, value_enum)]
        kind: CliEdgeKind,
        /// New edge polarity
        #[arg(long, value_enum)]
        polarity: CliPolarity,
        /// Per-act authorship + invocation-correlation flags.
        #[command(flatten)]
        act: ActArgs,
    },
    /// Adjust the weight of an existing relationship.
    ///
    /// Sends `POST /api/relationships/{edge_handle}/reweight`.
    Reweight {
        /// Correlation ID of the relationship to reweight
        edge_handle: uuid::Uuid,
        /// New weight value
        #[arg(long)]
        weight: f64,
        /// Per-act authorship + invocation-correlation flags.
        #[command(flatten)]
        act: ActArgs,
    },
    /// Retract (soft-delete) an existing relationship.
    ///
    /// Sends `POST /api/relationships/{edge_handle}/fold`.
    Fold {
        /// Correlation ID of the relationship to fold
        edge_handle: uuid::Uuid,
        /// Optional human-readable reason for folding
        #[arg(long)]
        reason: Option<String>,
        /// Per-act authorship + invocation-correlation flags.
        #[command(flatten)]
        act: ActArgs,
    },
    /// Set a facet (typed property) on a relationship.
    ///
    /// Sends `POST /api/relationships/{edge_handle}/facets`. A facet here qualifies the *link* —
    /// e.g. which clause of a goal a task's `advances` edge is evidence for — rather than either
    /// endpoint. Authorizes through the same clauses as retype/reweight/fold.
    Facet {
        /// Correlation ID of the relationship to set the facet on
        edge_handle: uuid::Uuid,
        /// The facet's typed value payload, as a JSON string. With --key set, this is instead
        /// the ONE row's value under that key.
        #[arg(long)]
        values: String,
        /// Optional property key for a keyed single-row write (e.g. `anchored-at`): asserts
        /// --values as ONE row under this key instead of the clustering facet verb.
        #[arg(long)]
        key: Option<String>,
        /// Facet weight (default: 1.0)
        #[arg(long, default_value = "1.0")]
        weight: f64,
        /// Per-act authorship + invocation-correlation flags.
        #[command(flatten)]
        act: ActArgs,
    },
    /// List the live facets of a relationship.
    ///
    /// Sends `GET /api/relationships/{edge_handle}/facets`. Folding the edge folds its facets, so
    /// every row returned belongs to a live relationship.
    Facets {
        /// Correlation ID of the relationship to read
        edge_handle: uuid::Uuid,
    },
    /// Retract one facet row of a relationship.
    ///
    /// Sends `DELETE /api/relationships/{edge_handle}/facets/{property_id}`. The row id comes
    /// from `edge facets`. The row persists folded away — the read stops returning it — and
    /// the same address is free to re-assert, which mints a fresh row.
    FacetRetract {
        /// Correlation ID of the relationship whose facet is retracted
        edge_handle: uuid::Uuid,
        /// The facet row's id, as `edge facets` returned it
        property_id: uuid::Uuid,
        /// Per-act authorship + invocation-correlation flags.
        #[command(flatten)]
        act: ActArgs,
    },
}

/// `temper graph <cmd>` — the graph read surface.
#[derive(Subcommand)]
pub enum GraphCmd {
    /// Read what your work is built around — for a reader who has asked nothing.
    ///
    /// Ranks the resources you can see by how connected they are and returns the most
    /// connected of them **plus every edge among them**, so nothing comes back pointing at
    /// something that was not drawn. The response declares its own bounds, including how many
    /// resources it did not draw for having no connections at all.
    ///
    /// Wraps `GET /api/graph/entry`.
    Entry {
        /// Confine the ranking to these places — a context or cogmap ref, repeatable.
        ///
        /// Omitted, the ranking runs across everything you can see. Named, it answers
        /// "a place, and no question at all" — ranking within the place rather than across
        /// the whole corpus.
        #[arg(long = "in")]
        r#in: Vec<String>,
        /// How many marks to draw. Unset lets the service's ruled default stand; the service
        /// caps it regardless and says so.
        #[arg(short = 'k')]
        k: Option<i32>,
    },
    /// Move from where you are — walk outward from resources you already have.
    ///
    /// Walks your whole visible corpus from the given seeds; it is deliberately not confined
    /// to the result set of any earlier question. Each returned node carries its title, type,
    /// degree and an excerpt, so a walk answers without a `resource show` per node.
    ///
    /// Wraps `GET /api/graph/traverse`.
    Traverse {
        /// Seed to hop from — a resource ref, repeatable. At least one is required.
        #[arg(long = "from", required = true)]
        from: Vec<String>,
        /// Hops to walk (1..=3). Unset lets the service default it to 1.
        ///
        /// Out-of-range values are refused rather than clamped: the traversal response
        /// carries no bounds, so a clamped walk would be indistinguishable from the one you
        /// asked for.
        #[arg(long)]
        depth: Option<i32>,
    },
    /// The atlas home: the contexts you build in and the cognitive maps you research in.
    ///
    /// Wraps `GET /api/graph/home`.
    Home,
    /// A context's panorama: its containers and their composition, with the residual grouped.
    ///
    /// Wraps `GET /api/graph/contexts/panorama`.
    ContextPanorama {
        /// Context ref: `@me/<slug>`, `@<handle>/<slug>`, `+<team-slug>/<slug>`, or a UUID
        context: String,
        /// Property key the residual tray groups by (the service defaults to `doc_type`)
        #[arg(long = "group-by")]
        group_by: Option<String>,
        /// Doc-type treated as a container, repeatable (the service defaults to `goal`)
        #[arg(long = "container-type")]
        container_types: Vec<String>,
        /// Container-walk depth (the service defaults to 2 and clamps to 3)
        #[arg(long)]
        depth: Option<i32>,
    },
    /// Drill into a context: the subgraph composing one container, or one residual bucket.
    ///
    /// Wraps `GET /api/graph/contexts/composition`.
    ContextComposition {
        /// Context ref: `@me/<slug>`, `@<handle>/<slug>`, `+<team-slug>/<slug>`, or a UUID
        context: String,
        /// The container resource to drill (a resource ref)
        #[arg(long, conflicts_with = "group")]
        container: Option<String>,
        /// The residual bucket to drill, as `<group_key>:<group_value>`
        #[arg(long)]
        group: Option<String>,
        /// Doc-type treated as a container, repeatable (the service defaults to `goal`)
        #[arg(long = "container-type")]
        container_types: Vec<String>,
        /// Drill depth (the service defaults to 1 and clamps to 3)
        #[arg(long)]
        depth: Option<i32>,
        /// Container-walk depth for a `--group` drill; must match the panorama's `--depth`
        /// (the service defaults to 2)
        #[arg(long = "container-depth")]
        container_depth: Option<i32>,
    },
    /// The subgraph composing one or more regions.
    ///
    /// Wraps `GET /api/graph/regions/composition`.
    RegionComposition {
        /// A region id, repeatable
        #[arg(long = "region", required = true)]
        regions: Vec<uuid::Uuid>,
        /// Composition depth (the service defaults to 1 and clamps to 3)
        #[arg(long)]
        depth: Option<i32>,
    },
    /// A cognitive map's territory overview: territories, orphan nodes, and bridges.
    ///
    /// Wraps `GET /api/graph/cogmaps/{id}/panorama`.
    CogmapPanorama {
        /// Cognitive-map ref: a UUID or the decorated `slug-<uuid>` form
        cogmap: String,
        /// Lens override (defaults to the map's primary lens)
        #[arg(long)]
        lens: Option<uuid::Uuid>,
    },
    /// The neighborhood of focus resources inside one cognitive map.
    ///
    /// Wraps `POST /api/cogmaps/{id}/graph/slice`.
    CogmapSlice {
        /// Cognitive-map ref: a UUID or the decorated `slug-<uuid>` form
        cogmap: String,
        /// Focus resource, repeatable; at least one
        #[arg(long = "seed", required = true)]
        seeds: Vec<String>,
        /// Walk depth from the seeds (the service clamps to 10)
        #[arg(long, default_value_t = 1)]
        depth: u32,
        /// Edge kind to walk, repeatable (snake_case, e.g. `leads_to`); none walks every kind
        #[arg(long = "edge-kind")]
        edge_kinds: Vec<String>,
    },
    /// The newest event position, by event id, of many nodes and edges, in one call.
    ///
    /// For each element, the last event its trail (`temper trail`) shows you — event id, kind
    /// and time — or `newest: null` where the trail would be empty: the element does not exist,
    /// you cannot read it, or it has no event you may see. One entry per element, in the order
    /// given; a repeated element is answered each time.
    ///
    /// An event id is assigned when the event is appended, not when its transaction commits, so
    /// the position orders by id, as the trail does: a write committing after you read a position
    /// can carry an older id, and an unchanged position does not prove an unchanged element.
    ///
    /// Wraps `POST /api/graph/elements/positions`.
    Positions {
        /// Element as `node:<resource ref>` or `edge:<edge uuid>`; at least one and at most
        /// 200. Only a ref's trailing UUID is used.
        #[arg(required = true)]
        elements: Vec<String>,
    },
}

#[cfg(test)]
mod section_flag_tests {
    use super::*;
    use clap::CommandFactory;

    const REF: &str = "my-task-019e84ab-26ba-7560-9d34-c60d74a9fbe2";

    #[test]
    fn show_accepts_without_body_and_fields() {
        let cmd = Cli::command();
        let m = cmd.try_get_matches_from([
            "temper",
            "resource",
            "show",
            REF,
            "--without",
            "body",
            "--fields",
            "managed_meta,open_meta",
        ]);
        assert!(
            m.is_ok(),
            "show with --without body and --fields failed to parse: {:?}",
            m.err()
        );
    }

    /// **The combination the old design forbade.** `--meta-only` carried
    /// `conflicts_with = "edges"`, so "everything but the body, plus edges" could not be
    /// typed at all. Nothing conflicts now, and this is the parse-level half of the witness
    /// (`resource_sections::show_with_edges_without_body_is_accepted` is the resolution half).
    #[test]
    fn show_with_edges_without_body_parses() {
        let cmd = Cli::command();
        let m = cmd.try_get_matches_from([
            "temper",
            "resource",
            "show",
            REF,
            "--with",
            "edges",
            "--without",
            "body",
        ]);
        assert!(
            m.is_ok(),
            "--with edges --without body must parse: {:?}",
            m.err()
        );
    }

    /// `--edges` survives as the short spelling of `--with edges` and no longer conflicts
    /// with dropping the body — the one conflict edge this vocabulary retired.
    #[test]
    fn show_edges_no_longer_conflicts_with_dropping_the_body() {
        let cmd = Cli::command();
        let m = cmd.try_get_matches_from([
            "temper",
            "resource",
            "show",
            REF,
            "--without",
            "body",
            "--edges",
        ]);
        assert!(
            m.is_ok(),
            "--edges beside --without body must parse: {:?}",
            m.err()
        );
    }

    /// `--lineage` and `--provenance` carried `conflicts_with = "meta_only"` for the same
    /// reason `--edges` did, and lost it with the flag.
    #[test]
    fn show_lineage_and_provenance_compose_with_dropping_the_body() {
        let cmd = Cli::command();
        let m = cmd.try_get_matches_from([
            "temper",
            "resource",
            "show",
            REF,
            "--without",
            "body",
            "--lineage",
            "--provenance",
        ]);
        assert!(m.is_ok(), "no conflict edge survives: {:?}", m.err());
    }

    /// `--page` and `--offset` are the same axis in two units, so naming both is refused
    /// rather than resolved: there is no honest precedence between "start at row 40" and
    /// "start at page 3", and silently taking one would hand back a page the caller did not
    /// ask for and has no way to notice.
    #[test]
    fn page_and_offset_together_are_rejected() {
        let cmd = Cli::command();
        let m = cmd.try_get_matches_from([
            "temper", "resource", "list", "--type", "task", "--page", "3", "--offset", "40",
        ]);
        assert!(m.is_err(), "--page and --offset must conflict");
    }

    /// `--all` is an uncapped page, so it has no page number to count in.
    #[test]
    fn page_and_all_together_are_rejected() {
        let cmd = Cli::command();
        let m = cmd.try_get_matches_from([
            "temper", "resource", "list", "--type", "task", "--page", "2", "--all",
        ]);
        assert!(m.is_err(), "--page and --all must conflict");
    }

    /// Pages are 1-indexed and `--page 0` is refused at parse time. That refusal is what
    /// makes `resolve_list_offset`'s `page - 1` total.
    #[test]
    fn page_zero_is_rejected() {
        let cmd = Cli::command();
        let m = cmd.try_get_matches_from([
            "temper", "resource", "list", "--type", "task", "--page", "0",
        ]);
        assert!(m.is_err(), "--page is 1-indexed; 0 must not parse");

        let cmd = Cli::command();
        assert!(
            cmd.try_get_matches_from([
                "temper", "resource", "list", "--type", "task", "--page", "1",
            ])
            .is_ok(),
            "--page 1 is the first page"
        );
    }

    /// `list --with body` is refused at parse time — `list`'s value set omits it.
    #[test]
    fn list_never_offers_body() {
        let cmd = Cli::command();
        let m = cmd.try_get_matches_from([
            "temper", "resource", "list", "--type", "task", "--with", "body",
        ]);
        let err = m.expect_err("`list --with body` must not parse");
        let msg = err.to_string();
        assert!(
            msg.contains("open-meta"),
            "the refusal names what list DOES offer: {msg}"
        );
    }

    #[test]
    fn show_accepts_bare_ref_and_rejects_type_flag() {
        use clap::Parser;
        // A single ref positional parses.
        assert!(Cli::try_parse_from([
            "temper",
            "resource",
            "show",
            "my-task-019e84ab-26ba-7560-9d34-c60d74a9fbe2",
        ])
        .is_ok());
        // The removed --type flag is now an unknown arg → parse error.
        assert!(
            Cli::try_parse_from(["temper", "resource", "show", "some-ref", "--type", "task",])
                .is_err()
        );
    }

    #[test]
    fn goal_flag_is_first_class_on_create_update_and_list() {
        use clap::Parser;
        // task 019f3d55: `--goal` is now a first-class write flag on create/update (projects a
        // live `advances`→goal edge) AND the long-standing list filter. All three must parse.
        assert!(
            Cli::try_parse_from([
                "temper",
                "resource",
                "create",
                "--type",
                "task",
                "--title",
                "T",
                "--context",
                "@me/temper",
                "--goal",
                "some-goal-019e84ab-26ba-7560-9d34-c60d74a9fbe2",
            ])
            .is_ok(),
            "--goal must be accepted on create"
        );
        assert!(
            Cli::try_parse_from([
                "temper",
                "resource",
                "update",
                "my-task-019e84ab-26ba-7560-9d34-c60d74a9fbe2",
                "--goal",
                "some-goal-019e84ab-26ba-7560-9d34-c60d74a9fbe2",
            ])
            .is_ok(),
            "--goal must be accepted on update"
        );
        assert!(
            Cli::try_parse_from([
                "temper",
                "resource",
                "list",
                "--type",
                "task",
                "--goal",
                "some-goal-019e84ab-26ba-7560-9d34-c60d74a9fbe2",
            ])
            .is_ok(),
            "list --goal filter must remain valid"
        );
    }

    #[test]
    fn update_rejects_goal_and_clear_goal_together() {
        use clap::Parser;
        // --goal and --clear-goal are mutually exclusive (clap `conflicts_with`); supplying both
        // is a parse error, so the tri-state can never arrive ambiguous at the backend.
        assert!(
            Cli::try_parse_from([
                "temper",
                "resource",
                "update",
                "my-task-019e84ab-26ba-7560-9d34-c60d74a9fbe2",
                "--goal",
                "some-goal-019e84ab-26ba-7560-9d34-c60d74a9fbe2",
                "--clear-goal",
            ])
            .is_err(),
            "--goal and --clear-goal must conflict"
        );
    }

    #[test]
    fn trail_parses_node_and_edge_kinds() {
        use clap::Parser;
        let node = Cli::try_parse_from([
            "temper",
            "trail",
            "node",
            "my-task-019e84ab-26ba-7560-9d34-c60d74a9fbe2",
        ])
        .expect("trail node <ref> must parse");
        match node.command {
            Commands::Trail { kind, r#ref } => {
                assert_eq!(kind, CliElementKind::Node);
                assert_eq!(r#ref, "my-task-019e84ab-26ba-7560-9d34-c60d74a9fbe2");
            }
            _ => panic!("expected Trail"),
        }

        let edge = Cli::try_parse_from([
            "temper",
            "trail",
            "edge",
            "019e84ab-26ba-7560-9d34-c60d74a9fbe2",
        ])
        .expect("trail edge <ref> must parse");
        match edge.command {
            Commands::Trail { kind, .. } => assert_eq!(kind, CliElementKind::Edge),
            _ => panic!("expected Trail"),
        }
    }

    #[test]
    fn trail_rejects_unknown_kind() {
        use clap::Parser;
        assert!(
            Cli::try_parse_from(["temper", "trail", "bogus", "some-ref"]).is_err(),
            "an element kind other than node|edge must be a parse error"
        );
    }

    #[test]
    fn cogmap_grant_parses_profile_write() {
        use clap::Parser;
        let id = uuid::Uuid::now_v7();
        let cli = Cli::try_parse_from([
            "temper",
            "cogmap",
            "grant",
            "map-019e84ab-26ba-7560-9d34-c60d74a9fbe2",
            "--to-profile",
            &id.to_string(),
            "--write",
        ])
        .expect("cogmap grant --to-profile --write must parse");
        match cli.command {
            Commands::Cogmap {
                cmd:
                    CogmapCmd::Grant {
                        to_profile,
                        to_team,
                        write,
                        grant,
                        ..
                    },
            } => {
                assert_eq!(to_profile, Some(id));
                assert_eq!(to_team, None);
                assert!(write);
                assert!(!grant);
            }
            _ => panic!("expected Cogmap::Grant"),
        }
    }

    #[test]
    fn cogmap_revoke_parses_from_team() {
        use clap::Parser;
        let id = uuid::Uuid::now_v7();
        let cli = Cli::try_parse_from([
            "temper",
            "cogmap",
            "revoke",
            "map-019e84ab-26ba-7560-9d34-c60d74a9fbe2",
            "--from-team",
            &id.to_string(),
        ])
        .expect("cogmap revoke --from-team must parse");
        match cli.command {
            Commands::Cogmap {
                cmd:
                    CogmapCmd::Revoke {
                        from_profile,
                        from_team,
                        ..
                    },
            } => {
                // `--from-team` now accepts a slug/decorated/UUID ref (issue #366), carried
                // verbatim as a String and resolved client-side against the caller's teams.
                assert_eq!(from_team, Some(id.to_string()));
                assert_eq!(from_profile, None);
            }
            _ => panic!("expected Cogmap::Revoke"),
        }
    }

    #[test]
    fn cogmap_materialize_parses() {
        use clap::Parser;
        let cli = Cli::try_parse_from([
            "temper",
            "cogmap",
            "materialize",
            "my-map-00000000-0000-0000-0000-000000000001",
            "--threshold",
            "25",
        ])
        .expect("cogmap materialize should parse");

        match cli.command {
            Commands::Cogmap {
                cmd: CogmapCmd::Materialize { cogmap, threshold },
            } => {
                assert_eq!(cogmap, "my-map-00000000-0000-0000-0000-000000000001");
                assert_eq!(threshold, Some(25));
            }
            _ => panic!("expected cogmap materialize"),
        }
    }

    #[test]
    fn cogmap_materialize_threshold_is_optional() {
        use clap::Parser;
        let cli = Cli::try_parse_from(["temper", "cogmap", "materialize", "some-ref"])
            .expect("threshold is optional");
        match cli.command {
            Commands::Cogmap {
                cmd: CogmapCmd::Materialize { threshold, .. },
            } => assert_eq!(threshold, None),
            _ => panic!("expected cogmap materialize"),
        }
    }

    #[test]
    fn list_accepts_with_open_meta_and_fields() {
        let cmd = Cli::command();
        let m = cmd.try_get_matches_from([
            "temper",
            "resource",
            "list",
            "--type",
            "task",
            "--with",
            "open-meta",
            "--fields",
            "managed_meta",
        ]);
        assert!(
            m.is_ok(),
            "list with --with open-meta and --fields failed: {:?}",
            m.err()
        );
    }

    #[test]
    fn map_group_from_seen_parses_without_group_team() {
        use clap::Parser;
        let cli = Cli::try_parse_from([
            "temper",
            "admin",
            "saml",
            "map-group",
            "--idp-key",
            "acme-okta",
            "--from-seen",
        ])
        .expect("map-group --from-seen must parse without group/team positionals");
        match cli.command {
            Commands::Admin {
                action:
                    AdminAction::Saml {
                        action:
                            AdminSamlAction::MapGroup {
                                group,
                                team,
                                from_seen,
                                ..
                            },
                    },
            } => {
                assert!(from_seen);
                assert_eq!(group, None);
                assert_eq!(team, None);
            }
            _ => panic!("expected Admin::Saml::MapGroup"),
        }
    }

    #[test]
    fn map_group_mapping_form_requires_group_team() {
        use clap::Parser;
        // No --from-seen and no positionals → clap must reject.
        assert!(
            Cli::try_parse_from([
                "temper",
                "admin",
                "saml",
                "map-group",
                "--idp-key",
                "acme-okta"
            ])
            .is_err(),
            "map-group without --from-seen must require group and team"
        );
        // The mapping form with both positionals still parses.
        let cli = Cli::try_parse_from([
            "temper",
            "admin",
            "saml",
            "map-group",
            "--idp-key",
            "acme-okta",
            "engineers",
            "+platform",
        ])
        .expect("map-group with group+team must parse");
        match cli.command {
            Commands::Admin {
                action:
                    AdminAction::Saml {
                        action:
                            AdminSamlAction::MapGroup {
                                group,
                                team,
                                from_seen,
                                ..
                            },
                    },
            } => {
                assert!(!from_seen);
                assert_eq!(group.as_deref(), Some("engineers"));
                assert_eq!(team.as_deref(), Some("+platform"));
            }
            _ => panic!("expected Admin::Saml::MapGroup"),
        }
    }
}

#[cfg(test)]
mod version_flag_tests {
    use super::*;
    use clap::CommandFactory;

    /// `--online` without `--verify` must be a usage error, not a silent
    /// no-op — this repo's standing rule is that no flag silently does
    /// nothing. Enforced declaratively via `#[arg(long, requires = "verify")]`
    /// on `online`, and actually exercised here (not just documented) via
    /// `try_get_matches_from`.
    #[test]
    fn online_alone_is_a_usage_error() {
        let cmd = Cli::command();
        let m = cmd.try_get_matches_from(["temper", "version", "--online"]);
        assert!(m.is_err(), "--online without --verify must be rejected");
    }

    /// `--verify --online` together must parse cleanly — this is the whole
    /// point of the flag.
    #[test]
    fn verify_online_together_parses() {
        let cmd = Cli::command();
        let m = cmd.try_get_matches_from(["temper", "version", "--verify", "--online"]);
        assert!(
            m.is_ok(),
            "--verify --online must parse together: {:?}",
            m.err()
        );
    }

    /// `--verify --online --checksum` must still parse — the three-way
    /// composition this task's brief calls out explicitly.
    #[test]
    fn verify_online_checksum_all_together_parses() {
        let cmd = Cli::command();
        let m =
            cmd.try_get_matches_from(["temper", "version", "--verify", "--online", "--checksum"]);
        assert!(
            m.is_ok(),
            "--verify --online --checksum must parse together: {:?}",
            m.err()
        );
    }
}

#[cfg(test)]
mod invocation_parse_tests {
    use super::*;
    use clap::Parser;
    use temper_core::types::invocation::Disposition;

    const UUID: &str = "019e84ab-26ba-7560-9d34-c60d74a9fbe2";

    #[test]
    fn open_parses_into_variant() {
        let cli = Cli::try_parse_from([
            "temper",
            "invocation",
            "open",
            "--cogmap",
            UUID,
            "--trigger-kind",
            "manual",
        ])
        .expect("open should parse");
        match cli.command {
            Commands::Invocation {
                cmd:
                    InvocationCmd::Open {
                        cogmap,
                        parent,
                        trigger_kind,
                    },
            } => {
                assert_eq!(cogmap, UUID);
                assert!(parent.is_none());
                assert_eq!(trigger_kind, "manual");
            }
            _ => panic!("expected invocation open variant"),
        }
    }

    #[test]
    fn close_parses_into_variant() {
        let cli = Cli::try_parse_from([
            "temper",
            "invocation",
            "close",
            UUID,
            "--disposition",
            "completed",
        ])
        .expect("close should parse");
        match cli.command {
            Commands::Invocation {
                cmd:
                    InvocationCmd::Close {
                        invocation,
                        disposition,
                        outcome,
                    },
            } => {
                assert_eq!(invocation, UUID);
                assert_eq!(disposition, DispositionArg::Completed);
                assert_eq!(disposition.to_core(), Disposition::Completed);
                assert!(outcome.is_none());
            }
            _ => panic!("expected invocation close variant"),
        }
    }
}

#[cfg(test)]
mod skill_content_verb_tests {
    use super::*;

    /// Every CLI verb the installable skill content names must resolve against the clap
    /// command tree.
    ///
    /// Issue #330 was filed because `skill-content/cognitive-maps.md` told an agent that
    /// `facet_set` was "agent-surface only" when `temper resource facet` had existed all
    /// along. Prose cannot be type-checked; its referents can. If a verb is renamed or
    /// removed, this fails and points at the doc that now lies.
    #[test]
    fn every_verb_named_by_the_skill_content_resolves() {
        use clap::CommandFactory;

        // The verb paths asserted by crates/temper-cli/skill-content/*.md.
        const DOCUMENTED_VERBS: &[&[&str]] = &[
            &["resource", "create"],
            &["resource", "show"],
            &["resource", "update"],
            &["resource", "list"],
            &["resource", "facet"],
            &["resource", "grant"],
            &["resource", "revoke"],
            &["edge", "assert"],
            &["edge", "fold"],
            &["cogmap", "materialize"],
            &["cogmap", "shape"],
            &["cogmap", "analytics"],
            &["cogmap", "grant"],
            &["invocation", "open"],
            &["invocation", "close"],
            &["invocation", "show"],
            &["search"],
            &["context", "analytics"],
            &["context", "share"],
            &["skill", "generate"],
            &["skill", "install"],
            &["invitations"],
            &["team", "create"],
            &["team", "list"],
            &["team", "show"],
            &["team", "add-member"],
            &["team", "invite"],
            &["team", "join"],
            &["team", "decline"],
            &["team", "invitations"],
            &["team", "set-role"],
            &["team", "remove-member"],
            &["team", "leave"],
            &["team", "update"],
            &["team", "reassign"],
            &["team", "delete"],
        ];

        let root = Cli::command();
        for path in DOCUMENTED_VERBS {
            let mut node = &root;
            for (depth, segment) in path.iter().enumerate() {
                node = node.find_subcommand(segment).unwrap_or_else(|| {
                    panic!(
                        "skill content names `temper {}`, but `{segment}` does not resolve \
                         (depth {depth}). Either restore the verb or fix the docs.",
                        path.join(" ")
                    )
                });
            }
        }
    }
}

#[cfg(test)]
mod graph_command_tests {
    use super::*;
    use clap::Parser;

    const A: &str = "alpha-019e84ab-26ba-7560-9d34-c60d74a9fbe2";
    const B: &str = "beta-019e84ab-26ba-7560-9d34-c60d74a9fbe3";

    #[test]
    fn entry_parses_with_nothing_named() {
        let cli = Cli::parse_from(["temper", "graph", "entry"]);
        match cli.command {
            Commands::Graph {
                cmd: GraphCmd::Entry { r#in, k },
            } => {
                assert!(r#in.is_empty(), "no anchors means the whole visible corpus");
                assert_eq!(k, None, "k unset lets the service's ruled default stand");
            }
            _ => panic!("expected graph entry"),
        }
    }

    #[test]
    fn entry_collects_repeated_anchors_and_k() {
        let cli = Cli::parse_from(["temper", "graph", "entry", "--in", A, "--in", B, "-k", "40"]);
        match cli.command {
            Commands::Graph {
                cmd: GraphCmd::Entry { r#in, k },
            } => {
                assert_eq!(r#in, vec![A.to_string(), B.to_string()]);
                assert_eq!(k, Some(40));
            }
            _ => panic!("expected graph entry"),
        }
    }

    #[test]
    fn traverse_collects_repeated_seeds() {
        let cli = Cli::parse_from(["temper", "graph", "traverse", "--from", A, "--from", B]);
        match cli.command {
            Commands::Graph {
                cmd: GraphCmd::Traverse { from, depth },
            } => {
                assert_eq!(from, vec![A.to_string(), B.to_string()]);
                assert_eq!(depth, None, "unset depth is omitted from the wire entirely");
            }
            _ => panic!("expected graph traverse"),
        }
    }

    #[test]
    fn traverse_takes_a_depth() {
        let cli = Cli::parse_from(["temper", "graph", "traverse", "--from", A, "--depth", "2"]);
        match cli.command {
            Commands::Graph {
                cmd: GraphCmd::Traverse { depth, .. },
            } => assert_eq!(depth, Some(2)),
            _ => panic!("expected graph traverse"),
        }
    }

    /// Clap must NOT range-check `--depth`. The refusal is ours, in
    /// `actions::graph::validate_traverse_bounds`, because only it can explain *why* an
    /// out-of-range depth is refused rather than clamped. A clap `value_parser` range would
    /// produce a terse message that names the bound and not the reason.
    #[test]
    fn an_out_of_range_depth_parses_so_our_refusal_is_the_one_the_caller_reads() {
        let cli = Cli::parse_from(["temper", "graph", "traverse", "--from", A, "--depth", "9"]);
        match cli.command {
            Commands::Graph {
                cmd: GraphCmd::Traverse { depth, .. },
            } => assert_eq!(
                depth,
                Some(9),
                "clap accepts it; the action layer refuses it"
            ),
            _ => panic!("expected graph traverse"),
        }
    }

    /// `--from` is what makes a traversal a traversal; clap enforces its presence so the action
    /// layer's empty-seed refusal is a belt-and-braces case rather than the only guard.
    #[test]
    fn traverse_without_seeds_is_rejected_by_clap() {
        assert!(Cli::try_parse_from(["temper", "graph", "traverse"]).is_err());
    }
}

#[cfg(test)]
mod data_artifact_list_tests {
    use super::*;
    use clap::Parser;
    use temper_core::types::data_artifact::{ArtifactCursor, ArtifactPage};
    use temper_core::types::ids::DataArtifactId;

    const R: &str = "alpha-019e84ab-26ba-7560-9d34-c60d74a9fbe2";

    /// The paging flags of `data-artifact list`, as parsed.
    type Paging = (
        Option<u32>,
        Option<CliSortOrder>,
        Option<chrono::DateTime<chrono::Utc>>,
        Option<uuid::Uuid>,
    );

    fn paging(args: &[&str]) -> Paging {
        let argv = ["temper", "data-artifact", "list", R]
            .iter()
            .chain(args)
            .copied();
        match Cli::try_parse_from(argv).expect("parses").command {
            Commands::DataArtifact {
                action:
                    DataArtifactAction::List {
                        limit,
                        order,
                        after_created,
                        after_id,
                        ..
                    },
            } => (limit, order, after_created, after_id),
            _ => panic!("expected data-artifact list"),
        }
    }

    /// No paging flag parses to no paging at all: clap supplies no default page size. FAILS IF
    /// `--limit` gains a default, which would page the unbounded answer.
    #[test]
    fn no_paging_flag_parses_to_no_paging() {
        assert_eq!(paging(&[]), (None, None, None, None));
    }

    /// Each paging flag parses to its typed value. FAILS IF a flag is renamed or `--order`
    /// accepts a value other than `asc`/`desc`.
    #[test]
    fn the_paging_flags_parse() {
        let id = uuid::Uuid::from_u128(7);
        let id_arg = id.to_string();
        let (limit, order, created, after_id) = paging(&[
            "--limit",
            "3",
            "--order",
            "desc",
            "--after-created",
            "2026-10-19T12:30:45.123456Z",
            "--after-id",
            id_arg.as_str(),
        ]);
        assert_eq!(limit, Some(3));
        assert_eq!(order, Some(CliSortOrder::Desc));
        assert_eq!(
            created.map(|c| c.timestamp_subsec_micros()),
            Some(123_456),
            "sub-second digits survive the flag"
        );
        assert_eq!(after_id, Some(id));
        assert!(
            Cli::try_parse_from(["temper", "data-artifact", "list", R, "--order", "newest"])
                .is_err()
        );
    }

    /// `next` as the envelope prints it, fed back through `--after-created` and `--after-id`,
    /// is the same position. FAILS IF the envelope's `created` loses precision or the flag's
    /// parser reads it differently: a position that does not round-trip exactly is a defect.
    #[test]
    fn the_envelopes_next_round_trips_through_the_continuation_flags() {
        let next = ArtifactCursor {
            created: chrono::DateTime::parse_from_rfc3339("2026-10-19T12:30:45.123456789Z")
                .expect("literal parses")
                .with_timezone(&chrono::Utc),
            artifact_id: DataArtifactId::from(uuid::Uuid::from_u128(0x0123_4567_89ab_cdef)),
        };
        let printed = serde_json::to_value(ArtifactPage {
            artifacts: Vec::new(),
            next: Some(next),
        })
        .expect("page serializes");
        let created = printed["next"]["created"].as_str().expect("a string");
        let artifact_id = printed["next"]["artifact_id"].as_str().expect("a string");
        let (_, _, after_created, after_id) = paging(&[
            "--limit",
            "2",
            "--after-created",
            created,
            "--after-id",
            artifact_id,
        ]);
        assert_eq!(after_created, Some(next.created), "printed as {created}");
        assert_eq!(after_id, Some(next.artifact_id.uuid()));
    }

    /// `--counts` is not paged; a paging flag beside it is refused, never ignored. FAILS IF any
    /// of the four leaves the conflict set.
    #[test]
    fn counts_refuses_every_paging_flag() {
        let id = uuid::Uuid::from_u128(7).to_string();
        for flag in [
            vec!["--limit", "2"],
            vec!["--order", "asc"],
            vec!["--after-created", "2026-10-19T12:30:45Z"],
            vec!["--after-id", id.as_str()],
        ] {
            let argv = ["temper", "data-artifact", "list", R, "--counts"]
                .into_iter()
                .chain(flag.iter().copied());
            assert!(
                Cli::try_parse_from(argv).is_err(),
                "--counts with {flag:?} must not parse"
            );
        }
        assert!(Cli::try_parse_from(["temper", "data-artifact", "list", R, "--counts"]).is_ok());
    }
}

#[cfg(test)]
mod data_artifact_ask_tests {
    use super::*;
    use clap::Parser;

    const SHAPE: &str = "019e84ab-26ba-7560-9d34-c60d74a9fbe2";
    const ASK: &str = r#"{"shape": "019e84ab-26ba-7560-9d34-c60d74a9fbe2"}"#;
    const WHERE: &str = r#"{"path": ["unit"], "op": {"op": "has_key"}}"#;

    fn parse(args: &[&str]) -> Result<Cli, clap::Error> {
        let argv = ["temper", "data-artifact", "ask"]
            .iter()
            .chain(args)
            .copied();
        Cli::try_parse_from(argv)
    }

    /// **`--ask` beside `--shape` or `--where` is a usage error, and so is neither**: one form of
    /// the ask per run, refused by clap before anything is read or sent. Bites: the
    /// `conflicts_with_all` dropped from `--ask`, or `required_unless_present` from it.
    #[test]
    fn a_mixed_or_missing_ask_is_a_usage_error() {
        for mixed in [
            vec!["--ask", ASK, "--shape", SHAPE],
            vec!["--ask", ASK, "--shape", SHAPE, "--where", WHERE],
        ] {
            let err = parse(&mixed)
                .err()
                .unwrap_or_else(|| panic!("{mixed:?} parsed"));
            assert_eq!(
                err.kind(),
                clap::error::ErrorKind::ArgumentConflict,
                "{mixed:?}"
            );
        }
        let missing = parse(&[]).err().expect("no ask is refused");
        assert_eq!(
            missing.kind(),
            clap::error::ErrorKind::MissingRequiredArgument
        );
        assert!(
            parse(&["--ask", ASK, "--where", WHERE]).is_err(),
            "--where beside --ask is refused"
        );
        assert!(
            parse(&["--where", WHERE]).is_err(),
            "--where without --shape is refused"
        );
    }

    /// Each form parses on its own, `--where` repeating, and the paging flags beside either.
    /// Bite: `--where` no longer repeatable, or `--after` dropped.
    #[test]
    fn each_form_parses_with_its_paging() {
        let after = r#"{"created": "2026-10-24T09:15:30Z", "artifact_id": "019e84ab-26ba-7560-9d34-c60d74a9fbe3"}"#;
        match parse(&["--ask", ASK, "--limit", "3", "--after", after])
            .expect("--ask parses")
            .command
        {
            Commands::DataArtifact {
                action:
                    DataArtifactAction::Ask {
                        ask,
                        shape,
                        predicates,
                        limit,
                        after: given,
                    },
            } => {
                assert_eq!(ask.as_deref(), Some(ASK));
                assert_eq!(shape, None);
                assert!(predicates.is_empty());
                assert_eq!(limit, Some(3));
                assert_eq!(given.as_deref(), Some(after));
            }
            _ => panic!("expected data-artifact ask"),
        }
        match parse(&["--shape", SHAPE, "--where", WHERE, "--where", WHERE])
            .expect("--shape with --where parses")
            .command
        {
            Commands::DataArtifact {
                action:
                    DataArtifactAction::Ask {
                        ask,
                        shape,
                        predicates,
                        ..
                    },
            } => {
                assert_eq!(ask, None);
                assert_eq!(shape.as_deref(), Some(SHAPE));
                assert_eq!(predicates, vec![WHERE.to_string(), WHERE.to_string()]);
            }
            _ => panic!("expected data-artifact ask"),
        }
    }
}

#[cfg(test)]
mod expect_args_tests {
    use super::ExpectArgs;
    use serde_json::{json, Value};
    use temper_core::error::TemperError;

    fn args(expect: Option<&str>, absent: &[&str]) -> ExpectArgs {
        ExpectArgs {
            expect: expect.map(String::from),
            expect_absent: absent.iter().map(|s| s.to_string()).collect(),
        }
    }

    fn refused(a: ExpectArgs) -> String {
        match a.into_meta_expect() {
            Err(TemperError::BadRequest(m)) => m,
            other => panic!("expected a bad request, got {other:?}"),
        }
    }

    /// No flag is no expectation: the write stays unconditional, exactly as before.
    #[test]
    fn no_flag_is_no_expectation() {
        assert_eq!(args(None, &[]).into_meta_expect().unwrap(), None);
    }

    /// `--expect` and `--expect-absent` combine into one expectation, each absent key as `null`.
    /// FAILS IF either flag is dropped or an absent key lands in the wrong tier.
    #[test]
    fn the_two_flags_combine_into_one_expectation() {
        let got = args(
            Some(r#"{"open":{"owner":"me"},"managed":{"temper-stage":"doing"}}"#),
            &["open:claim_id", "managed:temper-branch"],
        )
        .into_meta_expect()
        .unwrap()
        .expect("an expectation");
        assert_eq!(got.open.get("owner"), Some(&json!("me")));
        assert_eq!(got.open.get("claim_id"), Some(&Value::Null));
        assert_eq!(got.managed.get("temper-stage"), Some(&json!("doing")));
        assert_eq!(got.managed.get("temper-branch"), Some(&Value::Null));

        let only_absent = args(None, &["open:claim_id"])
            .into_meta_expect()
            .unwrap()
            .expect("an expectation");
        assert_eq!(only_absent.open.len(), 1);
        assert!(only_absent.managed.is_empty());
    }

    /// The flags' own shape is checked here: an unknown member (never silently dropped), bad
    /// JSON, a malformed or keyless `--expect-absent`, and a key expected both present and absent.
    #[test]
    fn a_malformed_flag_is_refused_never_dropped() {
        assert!(refused(args(Some(r#"{"opne":{"k":1}}"#), &[])).contains("--expect"));
        assert!(refused(args(Some("not json"), &[])).contains("--expect"));
        assert!(refused(args(None, &["claim_id"])).contains("open:<key>"));
        assert!(refused(args(None, &["body:x"])).contains("open:<key>"));
        assert!(refused(args(None, &["open:"])).contains("names no key"));
        assert!(refused(args(
            Some(r#"{"open":{"claim_id":"me"}}"#),
            &["open:claim_id"]
        ))
        .contains("contradicts"));
        // Naming it absent twice is not a contradiction.
        assert!(
            args(Some(r#"{"open":{"claim_id":null}}"#), &["open:claim_id"])
                .into_meta_expect()
                .is_ok()
        );
    }
}
