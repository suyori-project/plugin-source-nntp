//! Startup configuration. Never read credentials directly from environment variables.

use crate::{DEFAULT_NNTP_TLS_PORT, NntpCredentials, NntpError, NntpServerConfig};
use std::{env, time::Duration};
use thiserror::Error;
use url::Url;

/// Public HTTP route prefix advertised by the standalone server.
pub const DEFAULT_STREAM_BASE_URL: &str = "http://127.0.0.1:8081/streams";
/// Default session lifetime, in seconds.
pub const DEFAULT_SESSION_TTL_SECS: u64 = 3600;
/// Default number of representative articles to probe with STAT.
pub const DEFAULT_PROBE_SAMPLE_SEGMENTS: usize = 3;

/// Errors loading the NNTP source.
#[derive(Debug, Error)]
pub enum NntpSourceError {
    /// Invalid configuration, naming only the offending key.
    #[error("invalid or missing NNTP setting: {0}")]
    Config(&'static str),
    /// Invalid NNTP server or credentials.
    #[error("NNTP server configuration error: {0}")]
    Nntp(#[from] NntpError),
    /// Ephemeral stream signing key could not be generated.
    #[error("stream signing initialization failed")]
    Signing,
}

/// Runtime settings shared by the standalone and mounted HTTP service.
#[derive(Debug, Clone)]
pub struct NntpSourceConfig {
    /// An upstream is mandatory for a playback mount.
    pub server: Option<NntpServerConfig>,
    /// Absolute HTTP(S) origin and mount path ending in /streams.
    pub stream_base_url: String,
    /// Absolute lifetime of each signed session.
    pub session_ttl: Duration,
    /// Maximum number of representative articles to probe by STAT.
    pub probe_sample_segments: usize,
}

impl Default for NntpSourceConfig {
    fn default() -> Self {
        Self {
            server: None,
            stream_base_url: DEFAULT_STREAM_BASE_URL.into(),
            session_ttl: Duration::from_secs(DEFAULT_SESSION_TTL_SECS),
            probe_sample_segments: DEFAULT_PROBE_SAMPLE_SEGMENTS,
        }
    }
}

impl NntpSourceConfig {
    /// Validate configuration before exposing a stream route.
    pub fn validate(&self) -> Result<(), NntpSourceError> {
        let err = NntpSourceError::Config;
        self.server.as_ref().ok_or(err("host"))?.validate()?;
        if !valid_stream_base(&self.stream_base_url) {
            return Err(err("stream_base_url"));
        }
        if !(1..=86400).contains(&self.session_ttl.as_secs()) {
            return Err(err("session_ttl_secs"));
        }
        if !(1..=3).contains(&self.probe_sample_segments) {
            return Err(err("probe_sample_segments"));
        }
        Ok(())
    }

    /// Load the standalone binary's SUYORI_NNTP_* environment settings.
    pub fn from_env() -> Result<Self, NntpSourceError> {
        let err = NntpSourceError::Config;
        let host = setting("HOST")?.ok_or(err("HOST"))?;
        let mut server = NntpServerConfig::tls(host);
        server.port = number("PORT", u64::from(DEFAULT_NNTP_TLS_PORT))?
            .try_into()
            .map_err(|_| err("PORT"))?;
        server.tls = match setting("TLS")?.as_deref() {
            None | Some("true" | "1") => true,
            Some("false" | "0") => false,
            _ => return Err(err("TLS")),
        };
        if env::var_os("SUYORI_NNTP_USERNAME").is_some()
            || env::var_os("SUYORI_NNTP_PASSWORD").is_some()
        {
            return Err(err("use USER_FILE and PASSWORD_FILE"));
        }
        server.credentials = match (setting("USER_FILE")?, setting("PASSWORD_FILE")?) {
            (Some(user), Some(password)) => Some(NntpCredentials::from_files(&user, &password)?),
            (None, None) => None,
            _ => return Err(err("USER_FILE and PASSWORD_FILE")),
        };
        if let Some(ca) = setting("CA_FILE")? {
            server.set_ca_file(&ca)?;
        }
        server.connect_timeout = Duration::from_secs(number("TIMEOUT_SECS", 15)?);
        server.command_timeout = server.connect_timeout;
        let config = Self {
            server: Some(server),
            stream_base_url: setting("STREAM_BASE_URL")?
                .unwrap_or_else(|| DEFAULT_STREAM_BASE_URL.into()),
            session_ttl: Duration::from_secs(number("SESSION_TTL_SECS", DEFAULT_SESSION_TTL_SECS)?),
            ..Self::default()
        };
        config.validate()?;
        Ok(config)
    }
}

pub(crate) fn valid_stream_base(value: &str) -> bool {
    Url::parse(value).is_ok_and(|url| {
        matches!(url.scheme(), "http" | "https")
            && url.host().is_some()
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none()
            && url.path().ends_with("/streams")
            && url.as_str() == value
    })
}

fn setting(name: &'static str) -> Result<Option<String>, NntpSourceError> {
    match env::var(format!("SUYORI_NNTP_{name}")) {
        Ok(v) if !v.trim().is_empty() => Ok(Some(v.trim().into())),
        Err(env::VarError::NotPresent) => Ok(None),
        _ => Err(NntpSourceError::Config(name)),
    }
}

fn number(name: &'static str, default: u64) -> Result<u64, NntpSourceError> {
    setting(name)?.map_or(Ok(default), |v| {
        v.parse().map_err(|_| NntpSourceError::Config(name))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_ambiguous_or_unmounted_base_urls() {
        assert!(valid_stream_base(
            "https://media.example.invalid/plugins/source_nntp/streams"
        ));
        for url in [
            "https://example.invalid/stream",
            "https://example.invalid/streams/",
            "ftp://example.invalid/streams",
            "https://user@example.invalid/streams",
            "https://example.invalid/streams?x=1",
            "https://example.invalid/streams#x",
            "https://example.invalid/a/../streams",
        ] {
            assert!(!valid_stream_base(url));
        }
    }

    #[test]
    fn settings_bound_probe_count_ttl_and_timeouts() {
        let mut cfg = NntpSourceConfig {
            server: Some(NntpServerConfig::tls("news.example.invalid")),
            ..Default::default()
        };
        assert!(cfg.validate().is_ok());
        cfg.session_ttl = Duration::from_secs(86401);
        assert!(cfg.validate().is_err());
        cfg.session_ttl = Duration::from_secs(60);
        cfg.probe_sample_segments = 0;
        assert!(cfg.validate().is_err());
        cfg.probe_sample_segments = 1;
        cfg.server.as_mut().unwrap().connect_timeout = Duration::ZERO;
        assert!(cfg.validate().is_err());
    }
}
