//! Protocol-generic NNTP source. Mount [try_build_axum_router] to serve ConnectRPC
//! and signed media requests from one shared session registry.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

mod archive;
mod config;
mod http;
mod lifecycle;
mod media;
pub mod nntp;
pub mod nzb;
mod session;
mod source;
mod upstream;
mod yenc;

pub use config::{
    DEFAULT_PROBE_SAMPLE_SEGMENTS, DEFAULT_SESSION_TTL_SECS, DEFAULT_STREAM_BASE_URL,
    NntpSourceConfig, NntpSourceError,
};
pub use nntp::{
    ArticleStatus, DEFAULT_NNTP_TLS_PORT, NntpClient, NntpCredentials, NntpError, NntpServerConfig,
};
pub use nzb::{NzbDocument, NzbError, NzbFile, NzbSegment, parse_nzb};

use std::sync::Arc;
use suyori_contracts::CONTRACT_VERSION;
use suyori_contracts::buffa::EnumValue;
use suyori_contracts::connectrpc::Router;
use suyori_contracts::suyori::common::v1::MediaDomain;
use suyori_contracts::suyori::plugin::v1::{
    PluginCategory, PluginManifest, SourcePluginServiceExt,
};
use suyori_plugin_sdk::{ManifestBuilder, PluginServer, axum};

/// Stable plugin identity.
pub const PLUGIN_ID: &str = "source_nntp";

struct Inner {
    config: NntpSourceConfig,
    manifest: PluginManifest,
    upstream: Option<Arc<upstream::Upstream>>,
    sessions: Option<Arc<session::Registry>>,
}

/// Handler shared by lifecycle and source procedures.
#[derive(Clone)]
pub struct NntpSourcePlugin {
    inner: Arc<Inner>,
}

impl NntpSourcePlugin {
    /// RPC-only probing. A handler without the HTTP mount never issues playback URLs.
    pub fn new(config: NntpSourceConfig) -> Self {
        let upstream = config.server.clone().map(upstream::Upstream::new);
        Self::build(config, upstream, None)
    }

    fn build(
        config: NntpSourceConfig,
        upstream: Option<Arc<upstream::Upstream>>,
        sessions: Option<Arc<session::Registry>>,
    ) -> Self {
        Self {
            inner: Arc::new(Inner {
                manifest: build_manifest(&config),
                config,
                upstream,
                sessions,
            }),
        }
    }

    /// Count live playback sessions without exposing identifiers.
    pub async fn active_session_count(&self) -> usize {
        match &self.inner.sessions {
            Some(sessions) => sessions.count().await,
            None => 0,
        }
    }
}

/// Build the production router. The stream and RPC handlers share exactly one mount.
/// When nesting under a runner, include its prefix in the configured stream base URL.
pub fn try_build_axum_router(config: NntpSourceConfig) -> Result<axum::Router, NntpSourceError> {
    config.validate()?;
    let server = config
        .server
        .clone()
        .ok_or(NntpSourceError::Config("host"))?;
    let upstream = upstream::Upstream::new(server);
    let registry = session::Registry::new()?;
    let routes = http::routes(registry.clone(), upstream.clone());
    let plugin = NntpSourcePlugin::build(config, Some(upstream), Some(registry));
    Ok(build_server_from_plugin(plugin).with_http_routes(routes))
}

/// Initialize just the ConnectRPC probe service without any media endpoints.
pub fn build_server(config: NntpSourceConfig) -> PluginServer {
    build_server_from_plugin(NntpSourcePlugin::new(config))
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
