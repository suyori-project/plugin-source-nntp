//! Verified implicit TLS using public roots or one explicitly mounted CA bundle.

use super::{NntpClient, NntpError};
use rustls::pki_types::{CertificateDer, ServerName, pem::PemObject};
use rustls::{ClientConfig, RootCertStore};
use std::net::IpAddr;
use std::sync::Arc;
use std::time::Duration;
use suyori_plugin_sdk::{SecretString, read_secret_file};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;
use tokio::time::timeout;
use tokio_rustls::TlsConnector;

/// Standard implicit NNTP-over-TLS port.
pub const DEFAULT_NNTP_TLS_PORT: u16 = 563;

/// An NNTP identity loaded exclusively from mounted files. Debug output is redacted.
#[derive(Debug, Clone)]
pub struct NntpCredentials {
    pub(super) username: SecretString,
    pub(super) password: SecretString,
}

impl NntpCredentials {
    /// Read both AUTHINFO values from absolute file URIs.
    pub fn from_files(user_uri: &str, password_uri: &str) -> Result<Self, NntpError> {
        fn load(uri: &str) -> Result<SecretString, NntpError> {
            if !uri.starts_with("file:///") {
                return Err(NntpError::InvalidInput);
            }
            let value = read_secret_file(uri).map_err(|_| NntpError::InvalidInput)?;
            if value.expose().len() > 496 || value.expose().chars().any(char::is_control) {
                return Err(NntpError::InvalidInput);
            }
            Ok(value)
        }
        Ok(Self {
            username: load(user_uri)?,
            password: load(password_uri)?,
        })
    }
}

/// Upstream connection parameters. Use [Self::tls] unless using a loopback tunnel.
#[derive(Debug, Clone)]
pub struct NntpServerConfig {
    /// DNS name or IP address without scheme or port.
    pub host: String,
    /// Default port is 563.
    pub port: u16,
    /// Use implicit TLS. Plaintext is confined to anonymous literal loopback.
    pub tls: bool,
    /// Optional AUTHINFO credentials.
    pub credentials: Option<NntpCredentials>,
    /// Budget for connecting the transport.
    pub connect_timeout: Duration,
    /// Timeout per command, including the entire multiline response.
    pub command_timeout: Duration,
    roots: Option<RootCertStore>,
}

impl NntpServerConfig {
    /// Construct an implicit TLS connection on the standard port.
    pub fn tls(host: impl Into<String>) -> Self {
        Self {
            host: host.into(),
            port: DEFAULT_NNTP_TLS_PORT,
            tls: true,
            credentials: None,
            connect_timeout: Duration::from_secs(15),
            command_timeout: Duration::from_secs(15),
            roots: None,
        }
    }

    /// Configure a local TCP tunnel on a literal loopback IP. Credentials are forbidden.
    pub fn plaintext(host: impl Into<String>, port: u16) -> Self {
        Self {
            port,
            tls: false,
            ..Self::tls(host)
        }
    }

    /// Trust only the supplied PEM authorities. Name and certificate checks remain enabled.
    pub fn set_ca_file(&mut self, uri: &str) -> Result<(), NntpError> {
        let path = uri
            .strip_prefix("file://")
            .filter(|p| p.starts_with('/'))
            .ok_or(NntpError::InvalidInput)?;
        let mut roots = RootCertStore::empty();
        let certs = CertificateDer::pem_file_iter(path).map_err(|_| NntpError::InvalidInput)?;
        for cert in certs {
            roots
                .add(cert.map_err(|_| NntpError::InvalidInput)?)
                .map_err(|_| NntpError::InvalidInput)?;
        }
        if roots.is_empty() || !self.tls {
            return Err(NntpError::InvalidInput);
        }
        self.roots = Some(roots);
        Ok(())
    }

    /// Reject unsafe or incomplete connection settings before any network use.
    pub fn validate(&self) -> Result<(), NntpError> {
        if self.port == 0
            || ServerName::try_from(self.host.as_str()).is_err()
            || !self.tls
                && (self.credentials.is_some()
                    || self.roots.is_some()
                    || !self.host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback()))
            || [self.connect_timeout, self.command_timeout]
                .iter()
                .any(|t| t.is_zero() || *t > Duration::from_secs(120))
        {
            return Err(NntpError::InvalidInput);
        }
        Ok(())
    }
}

/// A rustls client configuration backed by public trust anchors and AWS-LC.
pub fn build_tls_client_config() -> Result<ClientConfig, NntpError> {
    tls_config(RootCertStore::from_iter(
        webpki_roots::TLS_SERVER_ROOTS.iter().cloned(),
    ))
}

fn tls_config(roots: RootCertStore) -> Result<ClientConfig, NntpError> {
    Ok(
        ClientConfig::builder_with_provider(
            Arc::new(rustls::crypto::aws_lc_rs::default_provider()),
        )
        .with_safe_default_protocol_versions()
        .map_err(|_| NntpError::Tls)?
        .with_root_certificates(roots)
        .with_no_client_auth(),
    )
}

pub(crate) trait Socket: AsyncRead + AsyncWrite + Send + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin> Socket for T {}
pub(crate) type Connection = NntpClient<Box<dyn Socket>>;

pub(crate) async fn connect(server: &NntpServerConfig) -> Result<Connection, NntpError> {
    server.validate()?;
    let socket = timeout(server.connect_timeout, dial(server))
        .await
        .map_err(|_| NntpError::Timeout)??;
    let mut client = NntpClient::from_stream(socket, server.command_timeout).await?;
    if let Some(creds) = server.credentials.as_ref() {
        client.authenticate(creds).await?;
    }
    Ok(client)
}

async fn dial(server: &NntpServerConfig) -> Result<Box<dyn Socket>, NntpError> {
    let tcp = TcpStream::connect((server.host.as_str(), server.port)).await?;
    tcp.set_nodelay(true)?;
    if !server.tls {
        return Ok(Box::new(tcp));
    }
    let config = match &server.roots {
        Some(roots) => tls_config(roots.clone())?,
        None => build_tls_client_config()?,
    };
    let connector = TlsConnector::from(Arc::new(config));
    let name = ServerName::try_from(server.host.clone()).map_err(|_| NntpError::Tls)?;
    let stream = connector
        .connect(name, tcp)
        .await
        .map_err(|_| NntpError::Tls)?;
    Ok(Box::new(stream))
}
