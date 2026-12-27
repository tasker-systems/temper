//! Domain types for temper-cloud — profiles, teams, access control, auth,
//! sync protocol, manifest, config, vault, search, reassign,
//! conflict resolution, device tracking, and events.
//!
//! All struct types derive `Debug, Clone, sqlx::FromRow` (database-backed)
//! or `Debug, Clone, serde::{Serialize, Deserialize}` (API types).
//! All enum types derive `Debug, Clone, Copy, PartialEq, Eq, sqlx::Type`
//! (Postgres enums) or add `Serialize, Deserialize` (API enums).

pub mod access_gate;
pub mod admin;
pub mod api;
pub mod artifact_ask;
pub mod audit;
pub mod auditor;
pub mod auth;
pub mod authorship;
pub mod blob;
pub mod citation_audit;
pub mod cognitive_maps;
pub mod config;
pub mod conflict;
pub mod connection;
pub mod context;
pub mod data_artifact;
pub mod data_artifact_shape;
pub mod delivery;
pub mod device;
pub mod diagnostics;
pub mod doc_type;
pub mod element_trail;
pub mod erasure;
pub mod error_details;
pub mod event;
pub mod facet_requests;
pub mod graph;
pub mod graph_atlas;
pub mod graph_context;
pub mod graph_home;
pub mod graph_territory;
pub mod home;
pub mod ids;
pub mod ingest;
pub mod invitation;
pub mod invocation;
pub mod invocation_requests;
pub mod lineage;
pub mod machine;
pub mod managed_meta;
pub mod materialize;
pub mod merge;
pub mod oidc_connector;
pub mod ownership;
pub mod precondition;
pub mod profile;
pub mod property_owner;
pub mod provenance;
pub mod query;
pub mod query_params;
pub mod reach;
pub mod reassign;
pub mod reblock;
pub mod reconcile;
pub mod relationship_events;
pub mod relationship_requests;
pub mod resource;
pub mod resource_grant;
pub mod resource_view;
pub mod saml_mapping;
pub mod schema;
pub mod search;
pub mod slack;
pub mod standing;
pub mod steward;
pub mod subscription;
pub mod team;
pub mod vault;
pub mod vault_config;
pub mod workflow_job;

pub use access_gate::{
    Entitlements, JoinRequest, JoinRequestStatus, JoinRequestWithProfile, PublicSystemSettings,
    SystemSettings,
};
pub use api::{HealthResponse, ProfileUpdateRequest, SearchParams, SearchResultRow};
pub use artifact_ask::{ArtifactAsk, ArtifactPredicate};
pub use audit::ResourceAuditRow;
pub use auth::{
    AuthClaims, AuthProvider, PrincipalKind, ReconcileRequest, ResolvePrincipalRequest,
    ResolvePrincipalResponse,
};
pub use authorship::{ActContext, ActInput, AgentAuthorship, ConfidenceBand};
pub use blob::BlobCommitResponse;
pub use citation_audit::CitationAuditRequest;
pub use config::{
    expand_tilde, global_config_path, load_config, load_config_from, AuthConfig, CloudConfig,
    CloudSection, CloudVaultConfig, MergePolicy, SkillConfig, SyncConfig, SyncSubscription,
    SyncSubscriptions, TemperConfig, UnifiedConfig, UnifiedSyncConfig, TEMPER_AUTH_PATH_ENV,
};
pub use conflict::{ConflictRecord, TemperSystemAnnotation};
pub use context::{ContextCreateRequest, ContextRow, ContextRowWithCounts};
pub use data_artifact::{
    ArtifactCountRow, ArtifactCursor, ArtifactListParams, ArtifactPage, ArtifactView,
};
pub use data_artifact_shape::{EnforcementMode, ShapeDeclareRequest, ShapeView};
pub use device::DeviceSyncState;
pub use diagnostics::{Diagnostic, DiagnosticLevel, ErrorPayload, PayloadDetails};
pub use element_trail::{
    ElementEvent, ElementKind, ElementPosition, ElementPositionEntry, ElementPositionsRequest,
    ElementPositionsResponse, ElementRef, EventTrail, MAX_ELEMENT_POSITIONS,
};
pub use event::{EventQuery, EventResponse};
pub use graph::{EdgeKind, Polarity};
pub use graph_atlas::{
    clamp_traversal_depth, AtlasEdge, AtlasEntry, AtlasNode, AtlasSubgraph, EntryBounds, NodeHome,
    SliceRequest, TRAVERSAL_DEPTH_RANGE, TRAVERSAL_MAX_SEEDS,
};
pub use graph_home::{AtlasHome, HomeCogmap, HomeContext};
pub use graph_territory::{Bridge, OrphanNode, Territory, TerritoryKind, TerritoryOverview};
pub use ids::{ContextId, DocTypeId, EventId, ProfileId, ResourceAuditId, ResourceId, RevisionId};
pub use ingest::{pack_chunks, unpack_chunks, IngestPayload, PackError, PackedChunk};
pub use invitation::{
    AcceptInvitationResponse, CreateInvitationRequest, InvitationStatus, TeamInvitation,
};
pub use lineage::{LineageNode, ResourceLineage};
pub use managed_meta::{
    ManagedMeta, MetaUpdatePayload, ResourceManifestRow, PROVENANCE_LLM_DISCOVERED,
    PROVENANCE_USER_CREATED,
};
pub use materialize::{
    ContextMaterializeInput, MaterializeAck, MaterializeDelta, MaterializeDeltaInput,
    MaterializeRequest, MaterializeTriggerInput, DEFAULT_MATERIALIZE_THRESHOLD,
};
pub use merge::{MergeResult, MergeStrategy, PushKind};
pub use ownership::ResourceOwnership;
pub use profile::{DeactivationCheck, Profile, ProfileAuthLink, ProfileWithEntitlements};
pub use reassign::{BulkReassignAck, BulkReassignRequest, ReassignAck, ReassignResourceRequest};
pub use resource::{BodyStorage, IngestEnded, IngestState};
pub use resource_view::{ResourceSection, ResourceView, SectionSet};
pub use slack::{
    IdpRevocation, SlackDisconnectRequest, SlackDisconnectResponse, SlackDisconnectedPrincipal,
};
pub use standing::StandingShape;
pub use steward::{
    AdvanceWatermarkAck, AdvanceWatermarkRequest, IngestDelta, StewardAdvanceWatermarkInput,
    StewardDeltaInput, DEFAULT_STEWARD_INGEST_THRESHOLD,
};
pub use team::{
    AddMemberRequest, ChangeRoleRequest, TeamCreateRequest, TeamDetail, TeamMemberDetail,
    TeamMemberRow, TeamMemberSource, TeamRole, TeamRow,
};
pub use vault::{IngestionSource, ResourceFrontmatter, VaultAddResult};
pub use vault_config::{DeviceOverrides, Subscription, SubscriptionOverride, VaultConfig};
