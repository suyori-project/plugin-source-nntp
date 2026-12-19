//! Protocol-generic NNTP-over-TLS Usenet streaming source plugin for Suyori.
//!
//! Implements `suyori.plugin.v1.PluginService` and `suyori.plugin.v1.SourcePluginService` for
//! `RELEASE_PROTOCOL_USENET_NZB`, with pure-Rust NZB parsing, async NNTP `AUTHINFO`/`STAT`
//! article probing over `rustls` + `webpki-roots`. Streaming and prewarming are unavailable.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod nntp;
pub mod nzb;

mod config;
mod lifecycle;
mod source;
pub use config::{
    DEFAULT_PROBE_SAMPLE_SEGMENTS, DEFAULT_SESSION_TTL_SECS, DEFAULT_STREAM_BASE_URL,
    NntpSourceConfig, NntpSourceError,
};
pub use nntp::{
    ArticleStatus, DEFAULT_NNTP_TLS_PORT, NntpClient, NntpCredentials, NntpError, NntpProber,
    NntpServerConfig, TcpNntpProber,
};
pub use nzb::{NzbDocument, NzbError, NzbFile, NzbSegment, parse_nzb};
use std::collections::HashMap;
use std::sync::Arc;
use suyori_contracts::CONTRACT_VERSION;
use suyori_contracts::buffa::EnumValue;
use suyori_contracts::connectrpc::Router;
use suyori_contracts::suyori::common::v1::MediaDomain;
use suyori_contracts::suyori::plugin::v1::{
    PluginCategory, PluginManifest, SourcePluginServiceExt,
};
use suyori_plugin_sdk::{ManifestBuilder, PluginServer};
use tokio::sync::RwLock;

/// Plugin manifest identifier registered with Suyori core.
pub const PLUGIN_ID: &str = "source_nntp";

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
