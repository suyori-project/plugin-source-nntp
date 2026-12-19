//! Environment configuration and secret file references.
use crate::{DEFAULT_NNTP_TLS_PORT, NntpCredentials, NntpError, NntpServerConfig};
use std::time::Duration;
use thiserror::Error;
use url::Url;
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

/// Runtime configuration for [`crate::NntpSourcePlugin`].
#[derive(Debug, Clone)]
pub struct NntpSourceConfig {
    /// Optional upstream NNTP server configuration (defaults to TLS on port `563`).
    pub server: Option<NntpServerConfig>,
    /// Internal HTTP stream URL base advertised in `MediaStreamDescriptor.stream_url`.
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
