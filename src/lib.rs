//! Protocol-generic NNTP-over-TLS Usenet streaming source plugin for Suyori.
//!
//! Implements `suyori.plugin.v1.PluginService` and `suyori.plugin.v1.SourcePluginService` for
//! `RELEASE_PROTOCOL_USENET_NZB`, with pure-Rust NZB parsing, async NNTP `AUTHINFO`/`STAT`
//! article probing over `rustls` + `webpki-roots`, and tracked on-demand byte-range sessions.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod nntp;
pub mod nzb;

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use suyori_contracts::CONTRACT_VERSION;
use suyori_contracts::buffa::{EnumValue, MessageField};
use suyori_contracts::buffa_types::google::protobuf::{Struct, Timestamp, value};
use suyori_contracts::connectrpc::{
    ConnectError, Encodable, RequestContext, Response, Router, ServiceRequest, ServiceResult,
};
use suyori_contracts::suyori::common::v1::{DeliveryMode, HdrProfile, MediaDomain};
use suyori_contracts::suyori::plugin::v1::{
    AvailabilityState, CandidateAvailability, CheckAvailabilityRequest, CheckAvailabilityResponse,
    GetSourceCapabilitiesRequest, GetSourceCapabilitiesResponse, MediaStreamDescriptor,
    PluginCategory, PluginManifest, ReleaseCandidate, ReleaseProtocol, ReleaseSourceSessionRequest,
    ReleaseSourceSessionResponse, ResolveStreamRequest, ResolveStreamResponse, SourceCapabilities,
    SourcePluginService, SourcePluginServiceExt,
};
use suyori_plugin_sdk::{
    ConfigValidation, HealthReport, ManifestBuilder, PluginLifecycle, PluginServer,
};
use thiserror::Error;
use tokio::sync::RwLock;
use url::Url;
use uuid::Uuid;

pub use nntp::{
    ArticleStatus, DEFAULT_NNTP_TLS_PORT, NntpClient, NntpCredentials, NntpError, NntpProber,
    NntpServerConfig, TcpNntpProber,
};
pub use nzb::{NzbDocument, NzbError, NzbFile, NzbSegment, parse_nzb};

/// Plugin manifest identifier registered with Suyori core.
pub const PLUGIN_ID: &str = "source_nntp";

/// Default stream base URL advertised in resolved descriptors.
pub const DEFAULT_STREAM_BASE_URL: &str = "http://127.0.0.1:8081/streams";

/// Default stream session TTL in seconds.
pub const DEFAULT_SESSION_TTL_SECS: u64 = 3600;

/// Default number of NZB segments sampled via `STAT` per availability or resolve probe.
pub const DEFAULT_PROBE_SAMPLE_SEGMENTS: usize = 3;

/// Errors returned while loading configuration for the NNTP source plugin.
#[derive(Debug, Error)]
pub enum NntpSourceError {
    /// Invalid configuration parameter.
    #[error("invalid configuration: {0}")]
    Config(String),

    /// Failed initializing NNTP credentials or parameters.
    #[error("NNTP configuration error: {0}")]
    Nntp(#[from] NntpError),
}

/// Runtime configuration for [`NntpSourcePlugin`].
#[derive(Debug, Clone)]
pub struct NntpSourceConfig {
    /// Optional upstream NNTP server configuration (defaults to TLS on port `563`).
    pub server: Option<NntpServerConfig>,
    /// Internal HTTP stream URL base advertised in [`MediaStreamDescriptor::stream_url`].
    pub stream_base_url: String,
    /// Lifetime of resolved NZB streaming sessions.
    pub session_ttl: Duration,
    /// Number of representative segments probed via `STAT` when a live NNTP server is configured.
    pub probe_sample_segments: usize,
}

impl Default for NntpSourceConfig {
    fn default() -> Self {
        Self {
            server: None,
            stream_base_url: DEFAULT_STREAM_BASE_URL.to_owned(),
            session_ttl: Duration::from_secs(DEFAULT_SESSION_TTL_SECS),
            probe_sample_segments: DEFAULT_PROBE_SAMPLE_SEGMENTS,
        }
    }
}

impl NntpSourceConfig {
    /// Load configuration from standard `SUYORI_NNTP_*` environment variables.
    ///
    /// Passwords are loaded strictly from `file://` secret files via
    /// [`suyori_plugin_sdk::read_secret_file`].
    pub fn from_env() -> Result<Self, NntpSourceError> {
        let mut config = Self::default();

        if let Ok(base) = std::env::var("SUYORI_NNTP_STREAM_BASE_URL") {
            let trimmed = base.trim();
            if !trimmed.is_empty() {
                Url::parse(trimmed).map_err(|err| {
                    NntpSourceError::Config(format!(
                        "invalid SUYORI_NNTP_STREAM_BASE_URL `{trimmed}`: {err}"
                    ))
                })?;
                config.stream_base_url = trimmed.to_owned();
            }
        }

        if let Ok(raw_ttl) = std::env::var("SUYORI_NNTP_SESSION_TTL_SECS") {
            let secs: u64 = raw_ttl.trim().parse().map_err(|_| {
                NntpSourceError::Config(
                    "SUYORI_NNTP_SESSION_TTL_SECS must be a positive integer".into(),
                )
            })?;
            if secs == 0 {
                return Err(NntpSourceError::Config(
                    "SUYORI_NNTP_SESSION_TTL_SECS must be greater than zero".into(),
                ));
            }
            config.session_ttl = Duration::from_secs(secs);
        }

        let timeout_secs = if let Ok(raw_timeout) = std::env::var("SUYORI_NNTP_TIMEOUT_SECS") {
            let secs: u64 = raw_timeout.trim().parse().map_err(|_| {
                NntpSourceError::Config(
                    "SUYORI_NNTP_TIMEOUT_SECS must be a positive integer".into(),
                )
            })?;
            if secs == 0 {
                return Err(NntpSourceError::Config(
                    "SUYORI_NNTP_TIMEOUT_SECS must be greater than zero".into(),
                ));
            }
            secs
        } else {
            15
        };

        if let Ok(host) = std::env::var("SUYORI_NNTP_HOST") {
            let trimmed_host = host.trim();
            if !trimmed_host.is_empty() {
                let port = match std::env::var("SUYORI_NNTP_PORT") {
                    Ok(raw) => raw.trim().parse::<u16>().map_err(|_| {
                        NntpSourceError::Config("SUYORI_NNTP_PORT must be a valid TCP port".into())
                    })?,
                    Err(_) => DEFAULT_NNTP_TLS_PORT,
                };
                let tls = match std::env::var("SUYORI_NNTP_TLS") {
                    Ok(raw) => parse_env_bool("SUYORI_NNTP_TLS", &raw)?,
                    Err(_) => true,
                };

                let credentials = load_credentials_from_env()?;
                let timeout = Duration::from_secs(timeout_secs);
                config.server = Some(NntpServerConfig {
                    host: trimmed_host.to_owned(),
                    port,
                    tls,
                    credentials,
                    connect_timeout: timeout,
                    command_timeout: timeout,
                });
            }
        }

        Ok(config)
    }
}

/// Active resolved NZB streaming session stored by [`NntpSourcePlugin`].
#[derive(Debug, Clone)]
pub struct ActiveNntpSession {
    /// Candidate identifier that originated this session.
    pub candidate_id: String,
    /// Selected primary video file metadata and ordered segments.
    pub file: NzbFile,
    /// Session expiration Unix timestamp in seconds.
    pub expires_at_unix: i64,
}

#[derive(Debug)]
struct Inner {
    config: NntpSourceConfig,
    manifest: PluginManifest,
    prober: Option<Arc<dyn NntpProber>>,
    sessions: RwLock<HashMap<String, ActiveNntpSession>>,
}

/// Suyori `PLUGIN_CATEGORY_SOURCE` plugin handler for protocol-generic NNTP Usenet streaming.
#[derive(Debug, Clone)]
pub struct NntpSourcePlugin {
    inner: Arc<Inner>,
}

impl NntpSourcePlugin {
    /// Construct an [`NntpSourcePlugin`] from configuration, wiring a real [`TcpNntpProber`]
    /// whenever `config.server` is configured.
    pub fn new(config: NntpSourceConfig) -> Self {
        let prober = config
            .server
            .clone()
            .map(|srv| Arc::new(TcpNntpProber::new(srv)) as Arc<dyn NntpProber>);
        let manifest = build_manifest(&config);
        Self {
            inner: Arc::new(Inner {
                config,
                manifest,
                prober,
                sessions: RwLock::new(HashMap::new()),
            }),
        }
    }

    /// Construct an [`NntpSourcePlugin`] with a custom [`NntpProber`] (useful for unit/mock tests).
    pub fn with_prober(config: NntpSourceConfig, prober: Arc<dyn NntpProber>) -> Self {
        let manifest = build_manifest(&config);
        Self {
            inner: Arc::new(Inner {
                config,
                manifest,
                prober: Some(prober),
                sessions: RwLock::new(HashMap::new()),
            }),
        }
    }

    /// Return the current count of tracked active NZB stream sessions.
    pub async fn active_session_count(&self) -> usize {
        self.inner.sessions.read().await.len()
    }

    /// Look up a currently tracked session by ID.
    pub async fn get_session(&self, session_id: &str) -> Option<ActiveNntpSession> {
        self.inner.sessions.read().await.get(session_id).cloned()
    }

    async fn prune_expired_sessions(&self, now_unix: i64) {
        let mut sessions = self.inner.sessions.write().await;
        sessions.retain(|_, s| s.expires_at_unix > now_unix);
    }

    async fn check_single_candidate(
        &self,
        candidate: &ReleaseCandidate,
        episode: Option<&suyori_contracts::suyori::common::v1::EpisodeRef>,
    ) -> CandidateAvailability {
        if candidate.protocol != EnumValue::from(ReleaseProtocol::RELEASE_PROTOCOL_USENET_NZB) {
            return unavailable_candidate(&candidate.candidate_id);
        }

        // Inspect embedded NZB metadata when supplied via candidate attributes.
        let mut matched_file_names = Vec::new();
        let mut matched_file_size_bytes = None;
        let mut message_ids_to_probe = Vec::new();

        if let Some(raw_nzb) = candidate.attributes.get("nzb_xml") {
            let Ok(doc) = parse_nzb(raw_nzb.as_bytes()) else {
                return unavailable_candidate(&candidate.candidate_id);
            };
            let Some(primary) = doc.select_primary_video_file(episode) else {
                return unavailable_candidate(&candidate.candidate_id);
            };
            matched_file_names.push(primary.filename.clone());
            matched_file_size_bytes = Some(primary.total_bytes);
            message_ids_to_probe =
                nzb::sample_file_segments(primary, self.inner.config.probe_sample_segments);
        } else if let Some(ids) = candidate
            .attributes
            .get("sample_message_ids")
            .or_else(|| candidate.attributes.get("message_id"))
        {
            message_ids_to_probe = ids
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect();
            if candidate.size_bytes > 0 {
                matched_file_size_bytes = Some(candidate.size_bytes);
            }
        } else if candidate.payload_uri.trim().is_empty() {
            return unavailable_candidate(&candidate.candidate_id);
        } else if candidate.size_bytes > 0 {
            matched_file_size_bytes = Some(candidate.size_bytes);
        }

        let state = if let Some(prober) = &self.inner.prober {
            if !message_ids_to_probe.is_empty() {
                match prober.probe_articles(&message_ids_to_probe).await {
                    Ok(results)
                        if !results.is_empty()
                            && results
                                .iter()
                                .all(|(_, status)| *status == ArticleStatus::Available) =>
                    {
                        AvailabilityState::AVAILABILITY_STATE_ON_DEMAND_STREAMABLE
                    }
                    _ => AvailabilityState::AVAILABILITY_STATE_UNAVAILABLE,
                }
            } else {
                match prober.check_reachability().await {
                    Ok(()) => AvailabilityState::AVAILABILITY_STATE_ON_DEMAND_STREAMABLE,
                    Err(_) => AvailabilityState::AVAILABILITY_STATE_UNAVAILABLE,
                }
            }
        } else {
            AvailabilityState::AVAILABILITY_STATE_ON_DEMAND_STREAMABLE
        };

        if state == AvailabilityState::AVAILABILITY_STATE_UNAVAILABLE {
            return unavailable_candidate(&candidate.candidate_id);
        }

        CandidateAvailability {
            candidate_id: candidate.candidate_id.clone(),
            state: EnumValue::from(state),
            matched_file_names,
            matched_file_size_bytes,
            ..Default::default()
        }
    }
}

/// Assemble a [`PluginServer`] pre-registered with `PluginService` and `SourcePluginService`.
pub fn build_server(config: NntpSourceConfig) -> PluginServer {
    let plugin = NntpSourcePlugin::new(config);
    build_server_from_plugin(plugin)
}

/// Assemble a [`PluginServer`] from an existing [`NntpSourcePlugin`] handle.
pub fn build_server_from_plugin(plugin: NntpSourcePlugin) -> PluginServer {
    PluginServer::with_lifecycle(plugin.clone())
        .register(move |router| Arc::new(plugin).register(router))
}

/// Build an in-memory ConnectRPC [`Router`] exposing both `PluginService` and `SourcePluginService`.
pub fn build_router(config: NntpSourceConfig) -> Router {
    build_server(config).into_router()
}

/// Build the validated [`PluginManifest`] for `source_nntp`.
pub fn build_manifest(config: &NntpSourceConfig) -> PluginManifest {
    let mut builder = ManifestBuilder::new(
        PLUGIN_ID,
        "NNTP Usenet Source",
        env!("CARGO_PKG_VERSION"),
        "AGPL-3.0-or-later",
    )
    .category(PluginCategory::PLUGIN_CATEGORY_SOURCE)
    .domain(MediaDomain::MEDIA_DOMAIN_ANIME)
    .domain(MediaDomain::MEDIA_DOMAIN_SHOW)
    .domain(MediaDomain::MEDIA_DOMAIN_MOVIE)
    .supports_batching(true);

    if let Some(srv) = &config.server
        && !srv.host.trim().is_empty()
    {
        builder = builder.egress_host(srv.host.clone());
    }

    builder.build().unwrap_or_else(|_| PluginManifest {
        id: PLUGIN_ID.to_owned(),
        name: "NNTP Usenet Source".to_owned(),
        version: env!("CARGO_PKG_VERSION").to_owned(),
        contract_version: CONTRACT_VERSION.to_owned(),
        license_spdx: "AGPL-3.0-or-later".to_owned(),
        categories: vec![EnumValue::from(PluginCategory::PLUGIN_CATEGORY_SOURCE)],
        supported_domains: vec![
            EnumValue::from(MediaDomain::MEDIA_DOMAIN_ANIME),
            EnumValue::from(MediaDomain::MEDIA_DOMAIN_SHOW),
            EnumValue::from(MediaDomain::MEDIA_DOMAIN_MOVIE),
        ],
        egress_hosts_hint: config
            .server
            .as_ref()
            .map(|s| vec![s.host.clone()])
            .unwrap_or_default(),
        supports_batching: true,
        ..Default::default()
    })
}

impl PluginLifecycle for NntpSourcePlugin {
    fn manifest(&self) -> &PluginManifest {
        &self.inner.manifest
    }

    async fn health_check(&self) -> HealthReport {
        let active_sessions = self.inner.sessions.read().await.len();
        let Some(prober) = &self.inner.prober else {
            return HealthReport::degraded("no upstream NNTP server configured")
                .with_detail("active_sessions", active_sessions.to_string())
                .with_detail("server_configured", "false");
        };

        let tls_flag = self
            .inner
            .config
            .server
            .as_ref()
            .map(|s| s.tls.to_string())
            .unwrap_or_else(|| "custom".to_owned());

        match prober.check_reachability().await {
            Ok(()) => HealthReport::healthy("nntp source reachable")
                .with_detail("active_sessions", active_sessions.to_string())
                .with_detail("server_configured", "true")
                .with_detail("tls", tls_flag),
            Err(err) => HealthReport::unhealthy(format!("nntp server unreachable: {err}"))
                .with_detail("active_sessions", active_sessions.to_string())
                .with_detail("server_configured", "true")
                .with_detail("tls", tls_flag),
        }
    }

    async fn validate_config(&self, config: Option<&Struct>) -> ConfigValidation {
        let mut validation = ConfigValidation::ok();
        let Some(cfg) = config else {
            if let Some(srv) = &self.inner.config.server {
                if !srv.tls {
                    validation = validation.with_warning(
                        "NNTP TLS is disabled; enable TLS on port 563 for production deployments",
                    );
                }
            } else {
                validation =
                    validation.with_warning("no upstream NNTP server configured (metadata-only)");
            }
            return validation;
        };

        if let Some(host_val) = cfg.fields.get("host") {
            match &host_val.kind {
                Some(value::Kind::StringValue(host)) if !host.trim().is_empty() => {}
                _ => {
                    validation = validation.with_error("`host` must be a non-empty hostname");
                }
            }
        }

        if let Some(port_val) = cfg.fields.get("port") {
            match &port_val.kind {
                Some(value::Kind::NumberValue(n))
                    if n.is_finite() && *n >= 1.0 && *n <= 65535.0 && n.fract() == 0.0 => {}
                _ => {
                    validation =
                        validation.with_error("`port` must be an integer between 1 and 65535");
                }
            }
        }

        if let Some(tls_val) = cfg.fields.get("tls") {
            match &tls_val.kind {
                Some(value::Kind::BoolValue(false)) => {
                    validation = validation.with_warning(
                        "NNTP TLS is disabled; enable TLS on port 563 for production deployments",
                    );
                }
                Some(value::Kind::BoolValue(true)) => {}
                _ => {
                    validation = validation.with_error("`tls` must be a boolean");
                }
            }
        }

        for secret_field in ["user_file", "password_file"] {
            if let Some(val) = cfg.fields.get(secret_field) {
                match &val.kind {
                    Some(value::Kind::StringValue(uri)) if uri.starts_with("file://") => {}
                    _ => {
                        validation = validation.with_error(format!(
                            "`{secret_field}` must be a file:// secret reference"
                        ));
                    }
                }
            }
        }

        if let Some(base_val) = cfg.fields.get("stream_base_url") {
            match &base_val.kind {
                Some(value::Kind::StringValue(raw)) if Url::parse(raw).is_ok() => {}
                _ => {
                    validation = validation.with_error("`stream_base_url` must be a valid URL");
                }
            }
        }

        validation
    }
}

impl SourcePluginService for NntpSourcePlugin {
    async fn get_source_capabilities<'a>(
        &'a self,
        _ctx: RequestContext,
        _request: ServiceRequest<'_, GetSourceCapabilitiesRequest>,
    ) -> ServiceResult<impl Encodable<GetSourceCapabilitiesResponse> + Send + use<'a>> {
        Ok(Response::new(GetSourceCapabilitiesResponse {
            capabilities: MessageField::some(SourceCapabilities {
                supported_protocols: vec![EnumValue::from(
                    ReleaseProtocol::RELEASE_PROTOCOL_USENET_NZB,
                )],
                supports_instant_cache_check: false,
                supports_direct_redirect: false,
                supports_byte_range_stream: true,
                supports_uncached_acquisition: false,
                supports_prewarm: false,
                ..Default::default()
            }),
            ..Default::default()
        }))
    }

    async fn check_availability<'a>(
        &'a self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, CheckAvailabilityRequest>,
    ) -> ServiceResult<impl Encodable<CheckAvailabilityResponse> + Send + use<'a>> {
        let req = request.to_owned_message();
        let episode = req.episode.into_option();
        let mut items = Vec::with_capacity(req.candidates.len());

        for candidate in &req.candidates {
            items.push(
                self.check_single_candidate(candidate, episode.as_ref())
                    .await,
            );
        }

        Ok(Response::new(CheckAvailabilityResponse {
            items,
            ..Default::default()
        }))
    }

    async fn resolve_stream<'a>(
        &'a self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, ResolveStreamRequest>,
    ) -> ServiceResult<impl Encodable<ResolveStreamResponse> + Send + use<'a>> {
        let req = request.to_owned_message();
        let candidate = req
            .candidate
            .into_option()
            .ok_or_else(|| ConnectError::invalid_argument("candidate is required"))?;

        if candidate.protocol != EnumValue::from(ReleaseProtocol::RELEASE_PROTOCOL_USENET_NZB) {
            return Err(ConnectError::invalid_argument(
                "only RELEASE_PROTOCOL_USENET_NZB candidates are supported",
            ));
        }

        if req.raw_payload.is_empty() {
            return Err(ConnectError::invalid_argument(
                "raw_payload containing NZB XML bytes is required",
            ));
        }

        let doc = parse_nzb(&req.raw_payload)
            .map_err(|err| ConnectError::invalid_argument(format!("invalid NZB payload: {err}")))?;

        let episode = req.episode.into_option();
        let selected_file = doc
            .select_primary_video_file(episode.as_ref())
            .cloned()
            .ok_or_else(|| {
                ConnectError::not_found("NZB document contains no playable media file")
            })?;

        if let Some(prober) = &self.inner.prober {
            let sample_ids =
                nzb::sample_file_segments(&selected_file, self.inner.config.probe_sample_segments);
            let probe_results =
                prober
                    .probe_articles(&sample_ids)
                    .await
                    .map_err(|err| match err {
                        NntpError::AuthFailed { .. } => {
                            ConnectError::permission_denied(err.to_string())
                        }
                        other => ConnectError::unavailable(format!("NNTP probe failed: {other}")),
                    })?;

            if probe_results
                .iter()
                .any(|(_, status)| *status != ArticleStatus::Available)
            {
                return Err(ConnectError::not_found(
                    "one or more NZB segments are unavailable on the configured NNTP server",
                ));
            }
        }

        let now_unix = current_unix_seconds();
        self.prune_expired_sessions(now_unix).await;

        let ttl_secs = i64::try_from(self.inner.config.session_ttl.as_secs()).unwrap_or(3600);
        let expires_at_unix = now_unix.saturating_add(ttl_secs);
        let session_id = Uuid::now_v7().to_string();

        let stream_url = format!(
            "{}/{}",
            self.inner.config.stream_base_url.trim_end_matches('/'),
            session_id
        );

        let hints = infer_media_hints(&selected_file.filename, &candidate);
        let size_bytes = selected_file.total_bytes;

        {
            let mut sessions = self.inner.sessions.write().await;
            sessions.insert(
                session_id.clone(),
                ActiveNntpSession {
                    candidate_id: candidate.candidate_id.clone(),
                    file: selected_file,
                    expires_at_unix,
                },
            );
        }

        tracing::info!(
            session_id = %session_id,
            candidate_id = %candidate.candidate_id,
            size_bytes = size_bytes,
            container = %hints.container,
            "registered NNTP on-demand stream session"
        );

        let descriptor = MediaStreamDescriptor {
            session_id,
            delivery_mode: EnumValue::from(DeliveryMode::DELIVERY_MODE_DIRECT_STREAM),
            stream_url,
            container: hints.container,
            video_codec: hints.video_codec,
            audio_codec: hints.audio_codec,
            hdr_profile: EnumValue::from(hints.hdr_profile),
            width: hints.width,
            height: hints.height,
            size_bytes,
            supports_byte_range: true,
            expires_at: MessageField::some(Timestamp {
                seconds: expires_at_unix,
                nanos: 0,
                ..Default::default()
            }),
            ..Default::default()
        };

        Ok(Response::new(ResolveStreamResponse {
            stream: MessageField::some(descriptor),
            ..Default::default()
        }))
    }

    async fn release_source_session<'a>(
        &'a self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, ReleaseSourceSessionRequest>,
    ) -> ServiceResult<impl Encodable<ReleaseSourceSessionResponse> + Send + use<'a>> {
        let req = request.to_owned_message();
        let session_id = req.session_id.trim();
        if session_id.is_empty() {
            return Err(ConnectError::invalid_argument("session_id is required"));
        }

        if let Some(session) = self.inner.sessions.write().await.remove(session_id) {
            tracing::info!(
                session_id = %session_id,
                candidate_id = %session.candidate_id,
                "released NNTP stream session"
            );
        }

        Ok(Response::new(ReleaseSourceSessionResponse::default()))
    }
}

fn unavailable_candidate(candidate_id: &str) -> CandidateAvailability {
    CandidateAvailability {
        candidate_id: candidate_id.to_owned(),
        state: EnumValue::from(AvailabilityState::AVAILABILITY_STATE_UNAVAILABLE),
        ..Default::default()
    }
}

fn load_credentials_from_env() -> Result<Option<NntpCredentials>, NntpSourceError> {
    let pass_uri = match std::env::var("SUYORI_NNTP_PASSWORD_FILE") {
        Ok(v) if !v.trim().is_empty() => v,
        _ => return Ok(None),
    };
    if !pass_uri.starts_with("file://") {
        return Err(NntpSourceError::Config(
            "SUYORI_NNTP_PASSWORD_FILE must start with `file://`".into(),
        ));
    }
    if let Ok(user_uri) = std::env::var("SUYORI_NNTP_USER_FILE") {
        if !user_uri.starts_with("file://") {
            return Err(NntpSourceError::Config(
                "SUYORI_NNTP_USER_FILE must start with `file://`".into(),
            ));
        }
        return Ok(Some(NntpCredentials::from_files(&user_uri, &pass_uri)?));
    }
    if let Ok(username) = std::env::var("SUYORI_NNTP_USERNAME") {
        return Ok(Some(NntpCredentials::from_username_and_password_file(
            username, &pass_uri,
        )?));
    }
    Err(NntpSourceError::Config(
        "SUYORI_NNTP_PASSWORD_FILE requires SUYORI_NNTP_USERNAME or SUYORI_NNTP_USER_FILE".into(),
    ))
}

fn parse_env_bool(name: &str, raw: &str) -> Result<bool, NntpSourceError> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Ok(true),
        "0" | "false" | "no" | "off" => Ok(false),
        _ => Err(NntpSourceError::Config(format!(
            "{name} must be a boolean (`true` or `false`)"
        ))),
    }
}

fn current_unix_seconds() -> i64 {
    let dur = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    i64::try_from(dur.as_secs()).unwrap_or(i64::MAX)
}

#[derive(Debug, Default)]
struct MediaHints {
    container: String,
    video_codec: String,
    audio_codec: String,
    hdr_profile: HdrProfile,
    width: u32,
    height: u32,
}

fn infer_media_hints(filename: &str, candidate: &ReleaseCandidate) -> MediaHints {
    let combined = format!("{} {}", candidate.title, filename).to_ascii_lowercase();
    let container = candidate
        .attributes
        .get("container")
        .cloned()
        .or_else(|| container_from_filename(filename).map(str::to_owned))
        .unwrap_or_default();

    let video_codec = candidate
        .attributes
        .get("video_codec")
        .cloned()
        .or_else(|| {
            if combined.contains("av1") {
                Some("av1".to_owned())
            } else if combined.contains("hevc")
                || combined.contains("h265")
                || combined.contains("h.265")
                || combined.contains("x265")
            {
                Some("hevc".to_owned())
            } else if combined.contains("vp9") {
                Some("vp9".to_owned())
            } else if combined.contains("h264")
                || combined.contains("h.264")
                || combined.contains("x264")
                || combined.contains("avc")
            {
                Some("h264".to_owned())
            } else {
                None
            }
        })
        .unwrap_or_default();

    let audio_codec = candidate
        .attributes
        .get("audio_codec")
        .cloned()
        .or_else(|| {
            if combined.contains("flac") {
                Some("flac".to_owned())
            } else if combined.contains("opus") {
                Some("opus".to_owned())
            } else if combined.contains("eac3") || combined.contains("ddp") {
                Some("eac3".to_owned())
            } else if combined.contains("ac3") {
                Some("ac3".to_owned())
            } else if combined.contains("dts") {
                Some("dts".to_owned())
            } else if combined.contains("aac") {
                Some("aac".to_owned())
            } else {
                None
            }
        })
        .unwrap_or_default();

    let hdr_profile = if combined.contains("dovi") || combined.contains("dolby.vision") {
        HdrProfile::HDR_PROFILE_DOLBY_VISION
    } else if combined.contains("hdr10+") {
        HdrProfile::HDR_PROFILE_HDR10_PLUS
    } else if combined.contains("hdr10") || combined.contains("hdr") {
        HdrProfile::HDR_PROFILE_HDR10
    } else if combined.contains("hlg") {
        HdrProfile::HDR_PROFILE_HLG
    } else {
        HdrProfile::HDR_PROFILE_UNSPECIFIED
    };

    let (width, height) = if combined.contains("2160p") || combined.contains("4k") {
        (3840, 2160)
    } else if combined.contains("1080p") {
        (1920, 1080)
    } else if combined.contains("720p") {
        (1280, 720)
    } else {
        (0, 0)
    };

    MediaHints {
        container,
        video_codec,
        audio_codec,
        hdr_profile,
        width,
        height,
    }
}

fn container_from_filename(name: &str) -> Option<&'static str> {
    let ext = name.rsplit_once('.')?.1.to_ascii_lowercase();
    match ext.as_str() {
        "mkv" => Some("matroska"),
        "mp4" | "m4v" => Some("mp4"),
        "webm" => Some("webm"),
        "ts" | "m2ts" | "mts" => Some("mpegts"),
        "mov" => Some("mov"),
        "avi" => Some("avi"),
        _ => None,
    }
}
