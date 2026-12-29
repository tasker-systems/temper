//! temper-client — Auth-aware HTTP client wrapping the temper cloud API.
//!
//! Shared by temper-cli, temper-mcp, and any future client. Handles JWT
//! lifecycle (login, refresh, logout), device identity, and typed methods
//! for every R5 API endpoint.

pub mod access;
pub mod admin;
pub mod auditor;
pub mod auth;
pub mod blobs;
pub mod cognitive_maps;
pub mod config;
pub mod connection;
pub mod contexts;
pub mod data_artifacts;
pub mod discovery;
pub mod endpoint;
pub mod error;
pub mod events;
pub mod facets;
pub mod graph;
pub mod health;
pub mod http;
pub mod ingest;
pub mod invocations;
pub mod login;
mod login_page;
pub mod m2m;
pub mod machine;
pub mod me;
pub(crate) mod ops;
pub mod profile;
pub mod query;
pub mod relationships;
pub mod resources;
pub mod schema;
pub mod search;
pub mod slack;
pub mod steward;
pub mod subscription;
pub mod teams;

use std::sync::Arc;

use error::{ClientError, Result};

/// Top-level client for the temper cloud API.
///
/// Provides typed sub-clients via accessor methods (`resources()`, `search()`,
/// etc.) and handles authentication lifecycle (login, logout, status).
///
/// Holds an `Arc<dyn TokenStore>` so every auth operation (token refresh,
/// status, logout) routes through the store chosen at construction time.
/// Cloud sessions bind `MemoryTokenStore`; local sessions bind
/// `DiskTokenStore`. There is no "default disk path" fallback at this
/// layer — a missing store is a programming error.
#[derive(Clone)]
pub struct TemperClient {
    http: http::HttpClient,
    oauth_config: Option<login::OAuthConfig>,
    store: Arc<dyn auth::TokenStore>,
}

impl std::fmt::Debug for TemperClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TemperClient")
            .field("http", &self.http)
            .field("has_oauth_config", &self.oauth_config.is_some())
            .finish()
    }
}

impl TemperClient {
    /// Create a new client targeting `base_url`.
    ///
    /// `device_id` is sent as `X-Temper-Device-Id` on every request for
    /// per-device manifest tracking. `surface` is sent as `X-Temper-Surface`
    /// and determines which `<handle>@<marker>` emitter the server attributes
    /// this client's writes to. `store` is the source of truth for token resolution.
    ///
    /// Returns [`crate::error::ClientError::NotConfigured`] when `base_url` is
    /// an endpoint [`crate::endpoint::validate_endpoint`] refuses — every
    /// request puts the bearer token on it, so the scheme is checked at
    /// construction, not per request.
    pub fn new(
        base_url: &str,
        device_id: Option<String>,
        surface: temper_workflow::operations::Surface,
        store: Arc<dyn auth::TokenStore>,
    ) -> crate::error::Result<Self> {
        Ok(Self {
            http: http::HttpClient::new(base_url, device_id, surface, Some(store.clone()))?,
            oauth_config: None,
            store,
        })
    }

    /// Create a new client with a pre-resolved token override.
    ///
    /// Used by `build_client_from` after resolving the current token from
    /// the store — the override path keeps the request path off any further
    /// store reads for the lifetime of this client. The store is still held
    /// for refresh / logout / status operations.
    ///
    /// `surface` carries the same meaning as in [`TemperClient::new`]: it is sent as
    /// `X-Temper-Surface` and selects the `<handle>@<marker>` emitter this client's
    /// writes are attributed to.
    pub fn with_token(
        base_url: &str,
        device_id: Option<String>,
        surface: temper_workflow::operations::Surface,
        token: String,
        store: Arc<dyn auth::TokenStore>,
    ) -> crate::error::Result<Self> {
        Ok(Self {
            http: http::HttpClient::with_token_override(base_url, device_id, surface, token)?,
            oauth_config: None,
            store,
        })
    }

    /// Create a client whose credential is held outside this process and attached in transit
    /// (`TEMPER_AUTH=ambient`; see [`auth::AmbientAuth`]).
    ///
    /// The facade's store is empty by construction, so refresh, logout and status have nothing
    /// to act on — this mode never loads, writes or exports a credential.
    pub fn ambient(
        base_url: &str,
        surface: temper_workflow::operations::Surface,
        auth: &auth::AmbientAuth,
    ) -> crate::error::Result<Self> {
        Ok(Self {
            http: http::HttpClient::ambient(base_url, surface, auth)?,
            oauth_config: None,
            store: Arc::new(auth::MemoryTokenStore::empty()),
        })
    }

    /// Whether this client's credential is held outside the process.
    pub fn is_ambient(&self) -> bool {
        self.http.is_ambient()
    }

    /// Whether this client mints its own token from a machine credential
    /// ([`auth::TokenStore::mints_on_load`]).
    pub fn mints_own_token(&self) -> bool {
        self.store.mints_on_load()
    }

    /// The API base URL this client sends every request to: the URL it was constructed with,
    /// trailing `/` trimmed. Built through [`config::build_client_from`] or
    /// [`config::build_ambient_client_from`], that is the value [`config::api_url`] resolved, so a
    /// caller reporting it reports the origin the requests use. `None` for an in-process client.
    pub fn base_url(&self) -> Option<&str> {
        self.http.base_url()
    }

    /// Create an in-process client with a pre-resolved token override.
    ///
    /// The wire-less counterpart of [`Self::with_token`]: every request is driven through
    /// `router` — the API's own assembled router — so the per-route constraints at that
    /// router (auth, rate, refusal mapping) are applied once, and the caller's `surface`
    /// rides the door as the trusted in-process extension. This is the binding the MCP door
    /// migrates onto: one execution path, parity by construction.
    pub fn in_process_with_token(
        router: axum::Router,
        surface: temper_workflow::operations::Surface,
        token: String,
        store: Arc<dyn auth::TokenStore>,
    ) -> crate::error::Result<Self> {
        Ok(Self {
            http: http::HttpClient::in_process_with_token_override(router, surface, token)?,
            oauth_config: None,
            store,
        })
    }

    /// Attach OAuth configuration for login and token refresh.
    pub fn with_oauth(mut self, config: login::OAuthConfig) -> Self {
        self.oauth_config = Some(config);
        self
    }

    /// Renew the stored grant once when the API refuses its access token. Does nothing without
    /// OAuth config, which says where a refresh goes.
    pub(crate) fn renewing_refused_tokens(mut self) -> Self {
        if let Some(oauth) = self.oauth_config.clone() {
            self.http = self.http.renewing_refused_tokens(self.store.clone(), oauth);
        }
        self
    }

    /// This client with a refused token left to stand, never renewed.
    ///
    /// For a request that may be abandoned part-way, such as one under a deadline: a renewal cut
    /// off after the sign-in server has rotated the refresh token loses the replacement.
    pub fn without_renewal(mut self) -> Self {
        self.http = self.http.without_renewal();
        self
    }

    /// Attach constructor-level default headers to the underlying transport —
    /// appended to every request this client sends, riding retries in one place.
    /// The relay's service credential and attribution carrier ride here
    /// (network-door design §D6).
    pub fn with_default_headers(mut self, headers: reqwest::header::HeaderMap) -> Self {
        self.http = self.http.with_default_headers(headers);
        self
    }

    /// Raise the underlying transport's retry budget for non-idempotent requests.
    /// Stock is `1` — a write is never replayed. The relay's client uses `2`, the
    /// ruled "1 retry on non-idempotent tool acts" (network-door design §2.1/§11.6).
    pub fn with_non_idempotent_attempts(mut self, attempts: u32) -> Self {
        self.http = self.http.with_non_idempotent_attempts(attempts);
        self
    }

    /// Swap in a shared connection pool (see
    /// [`crate::http::HttpClient::with_connection_pool`] — the network door's
    /// statelessness carve-out). The facade's token store still routes refresh /
    /// logout / status; for a relay client built from
    /// [`Self::with_token`] with an empty store there is nothing else to move.
    pub fn with_connection_pool(mut self, inner: reqwest::Client) -> Self {
        self.http = self.http.with_connection_pool(inner);
        self
    }

    /// Get a valid access token, refreshing via the token endpoint if needed.
    ///
    /// Requires OAuth config to have been set via [`with_oauth`](Self::with_oauth).
    pub async fn token(&self) -> Result<String> {
        let config = self
            .oauth_config
            .as_ref()
            .ok_or(ClientError::NotAuthenticated)?;
        auth::get_valid_token_for(&*self.store, config).await
    }

    // ----- Sub-client accessors -----

    /// System access sub-client.
    pub fn access(&self) -> access::AccessClient<'_> {
        access::AccessClient::new(&self.http)
    }

    /// Resource CRUD sub-client.
    pub fn resources(&self) -> resources::ResourceClient<'_> {
        resources::ResourceClient::new(&self.http)
    }

    /// Data artifact read sub-client.
    pub fn data_artifacts(&self) -> data_artifacts::DataArtifactsClient<'_> {
        data_artifacts::DataArtifactsClient::new(&self.http)
    }

    /// Relationship write sub-client (assert / retype / reweight / fold).
    pub fn relationships(&self) -> relationships::RelationshipClient<'_> {
        relationships::RelationshipClient::new(&self.http)
    }

    /// Facet write sub-client (set).
    pub fn facets(&self) -> facets::FacetClient<'_> {
        facets::FacetClient::new(&self.http)
    }

    /// Search sub-client.
    pub fn search(&self) -> search::SearchClient<'_> {
        search::SearchClient::new(&self.http)
    }

    /// Composed-query sub-client. Its method is `run`, not `query` — see [`query`].
    pub fn query(&self) -> query::QueryClient<'_> {
        query::QueryClient::new(&self.http)
    }

    /// Profile sub-client.
    pub fn profile(&self) -> profile::ProfileClient<'_> {
        profile::ProfileClient::new(&self.http)
    }

    /// Events sub-client.
    pub fn events(&self) -> events::EventClient<'_> {
        events::EventClient::new(&self.http)
    }

    /// Graph read sub-client — the entry orientation slice and the traversal walk.
    pub fn graph(&self) -> graph::GraphClient<'_> {
        graph::GraphClient::new(&self.http)
    }

    /// Context CRUD sub-client.
    pub fn contexts(&self) -> contexts::ContextClient<'_> {
        contexts::ContextClient::new(&self.http)
    }

    /// Reads about the caller's own work (`/api/me/...`).
    pub fn me(&self) -> me::MeClient<'_> {
        me::MeClient::new(&self.http)
    }

    /// Admin / system-settings sub-client (settings, promote, request review).
    pub fn admin(&self) -> admin::AdminClient<'_> {
        admin::AdminClient::new(&self.http)
    }

    /// Operator-only machine-principal registration.
    pub fn machine_clients(&self) -> machine::MachineClientsClient<'_> {
        machine::MachineClientsClient::new(&self.http)
    }

    /// Operator-only connection provisioning (temper's authed link to a remote system).
    pub fn connections(&self) -> connection::ConnectionsClient<'_> {
        connection::ConnectionsClient::new(&self.http)
    }

    /// Operator-only subscription management (a team/context/cogmap subscribes to a connection).
    pub fn subscriptions(&self) -> subscription::SubscriptionsClient<'_> {
        subscription::SubscriptionsClient::new(&self.http)
    }

    /// Team lifecycle sub-client (create / add-member / list).
    pub fn teams(&self) -> teams::TeamsClient<'_> {
        teams::TeamsClient::new(&self.http)
    }

    /// Blob sub-client (commit / read / list / relate / segmented upload).
    pub fn blobs(&self) -> blobs::BlobClient<'_> {
        blobs::BlobClient::new(&self.http)
    }

    /// Ingest sub-client.
    pub fn ingest(&self) -> ingest::IngestClient<'_> {
        ingest::IngestClient::new(&self.http)
    }

    /// Cognitive-map sub-client (reconcile).
    pub fn cognitive_maps(&self) -> cognitive_maps::CognitiveMapClient<'_> {
        cognitive_maps::CognitiveMapClient::new(&self.http)
    }

    /// Invocation-envelope sub-client (open / close / show / list).
    pub fn invocations(&self) -> invocations::InvocationsClient<'_> {
        invocations::InvocationsClient::new(&self.http)
    }

    /// Steward ingest-trigger sub-client (delta / advance-watermark).
    pub fn steward(&self) -> steward::StewardClient<'_> {
        steward::StewardClient::new(&self.http)
    }

    /// Schema sub-client (doc-type schemas, the open-meta convention).
    pub fn schema(&self) -> schema::SchemaClient<'_> {
        schema::SchemaClient::new(&self.http)
    }

    /// Service health sub-client (unauthenticated).
    pub fn health(&self) -> health::HealthClient<'_> {
        health::HealthClient::new(&self.http)
    }

    /// Auditor worker sub-client (dispatch / complete).
    pub fn auditor(&self) -> auditor::AuditorClient<'_> {
        auditor::AuditorClient::new(&self.http)
    }

    /// Slack account-link sub-client (disconnect).
    pub fn slack(&self) -> slack::SlackClient<'_> {
        slack::SlackClient::new(&self.http)
    }

    // ----- Auth lifecycle -----

    /// Run the OAuth2 PKCE login flow (opens browser, waits for callback).
    pub async fn auth_login(&self) -> Result<auth::StoredAuth> {
        let config = self.oauth_config.as_ref().ok_or_else(|| {
            ClientError::Other("no OAuth config — call with_oauth() first".into())
        })?;
        login::login(config, &*self.store).await
    }

    /// Remove stored authentication credentials via the bound store.
    pub fn auth_logout(&self) -> Result<()> {
        auth::clear_grant(&*self.store)
    }

    /// Return a summary of the current authentication state from the bound store.
    pub fn auth_status(&self) -> Result<auth::AuthStatus> {
        auth::auth_status(&*self.store)
    }
}
