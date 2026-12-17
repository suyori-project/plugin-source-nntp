//! Protocol-generic async NNTP client supporting NNTP-over-TLS (`rustls` + `webpki-roots`)
//! and plain TCP (for loopback mock testing or local TLS-terminating tunnels).

use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use rustls::pki_types::ServerName;
use rustls::{ClientConfig, RootCertStore};
use suyori_plugin_sdk::{SdkError, SecretString, read_secret_file};
use thiserror::Error;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::time::timeout;
use tokio_rustls::TlsConnector;

/// Standard NNTP-over-TLS port (RFC 8143).
pub const DEFAULT_NNTP_TLS_PORT: u16 = 563;

/// Errors returned by the async NNTP client.
#[derive(Debug, Error)]
pub enum NntpError {
    /// Failed reading a `file://` credential secret.
    #[error("credential load error: {0}")]
    Secret(#[from] SdkError),

    /// Invalid configuration or illegal NNTP command argument.
    #[error("invalid NNTP input: {0}")]
    InvalidInput(String),

    /// TCP connect or read/write timed out.
    #[error("NNTP operation timed out")]
    Timeout,

    /// Underlying network I/O error.
    #[error("NNTP I/O error: {0}")]
    Io(String),

    /// TLS configuration or handshake error.
    #[error("NNTP TLS error: {0}")]
    Tls(String),

    /// Authentication rejected by the NNTP server.
    #[error("NNTP authentication failed (code {code}): {message}")]
    AuthFailed {
        /// 3-digit NNTP response status code.
        code: u16,
        /// Server status text (never contains credentials).
        message: String,
    },

    /// Unexpected NNTP protocol response.
    #[error("unexpected NNTP response (code {code}): {message}")]
    Protocol {
        /// 3-digit NNTP response status code.
        code: u16,
        /// Server status text.
        message: String,
    },
}

/// Result of an NNTP `STAT <message-id>` article probe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArticleStatus {
    /// Server responded `223` (article exists).
    Available,
    /// Server responded `430` (no article with that message-id).
    NotFound,
}

/// NNTP `AUTHINFO USER` / `AUTHINFO PASS` credentials loaded from `file://` secrets.
#[derive(Debug, Clone)]
pub struct NntpCredentials {
    /// NNTP username.
    pub username: String,
    /// NNTP password wrapped in [`SecretString`] so `Debug` never leaks it.
    pub password: SecretString,
}

impl NntpCredentials {
    /// Load both username and password from `file://` secret files.
    pub fn from_files(user_uri: &str, password_uri: &str) -> Result<Self, NntpError> {
        let user = read_secret_file(user_uri)?;
        let password = read_secret_file(password_uri)?;
        let username = user.expose().to_owned();
        validate_command_token("username", &username)?;
        validate_command_token("password", password.expose())?;
        Ok(Self { username, password })
    }

    /// Load credentials with an explicit username and a `file://` password secret.
    pub fn from_username_and_password_file(
        username: impl Into<String>,
        password_uri: &str,
    ) -> Result<Self, NntpError> {
        let username = username.into();
        validate_command_token("username", &username)?;
        let password = read_secret_file(password_uri)?;
        validate_command_token("password", password.expose())?;
        Ok(Self { username, password })
    }
}

/// Upstream NNTP server connection parameters.
#[derive(Debug, Clone)]
pub struct NntpServerConfig {
    /// Server hostname or IP address.
    pub host: String,
    /// Server TCP port (default `563` for NNTP-over-TLS).
    pub port: u16,
    /// Connect using TLS (`rustls` + `webpki-roots`). Defaults to `true`.
    pub tls: bool,
    /// Optional `AUTHINFO USER/PASS` credentials.
    pub credentials: Option<NntpCredentials>,
    /// TCP + TLS connection timeout.
    pub connect_timeout: Duration,
    /// Per-command NNTP response timeout.
    pub command_timeout: Duration,
}

impl NntpServerConfig {
    /// Construct a TLS-enabled NNTP server configuration on default port `563`.
    pub fn tls(host: impl Into<String>) -> Self {
        Self {
            host: host.into(),
            port: DEFAULT_NNTP_TLS_PORT,
            tls: true,
            credentials: None,
            connect_timeout: Duration::from_secs(15),
            command_timeout: Duration::from_secs(15),
        }
    }

    /// Construct a plaintext TCP NNTP server configuration (intended for local loopback testing).
    pub fn plaintext(host: impl Into<String>, port: u16) -> Self {
        Self {
            host: host.into(),
            port,
            tls: false,
            credentials: None,
            connect_timeout: Duration::from_secs(15),
            command_timeout: Duration::from_secs(15),
        }
    }
}

/// Boxed async future alias used by [`NntpProber`].
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Result list returned by [`NntpProber::probe_articles`].
pub type ArticleProbeResults = Vec<(String, ArticleStatus)>;

/// Pluggable async interface for probing NNTP server reachability and article availability.
pub trait NntpProber: Send + Sync + fmt::Debug {
    /// Verify that the NNTP server accepts connections and (when configured) authenticates.
    fn check_reachability<'a>(&'a self) -> BoxFuture<'a, Result<(), NntpError>>;

    /// Probe whether each article `Message-ID` exists via NNTP `STAT`.
    fn probe_articles<'a>(
        &'a self,
        message_ids: &'a [String],
    ) -> BoxFuture<'a, Result<ArticleProbeResults, NntpError>>;
}

/// Default [`NntpProber`] implementation backed by real async TCP / TLS NNTP connections.
#[derive(Debug, Clone)]
pub struct TcpNntpProber {
    config: NntpServerConfig,
}

impl TcpNntpProber {
    /// Create a prober targeting the configured NNTP server.
    pub fn new(config: NntpServerConfig) -> Self {
        Self { config }
    }

    async fn run_reachability(&self) -> Result<(), NntpError> {
        let mut session = connect_and_authenticate(&self.config).await?;
        let _ = session.quit().await;
        Ok(())
    }

    async fn run_probe_articles(
        &self,
        message_ids: &[String],
    ) -> Result<ArticleProbeResults, NntpError> {
        let mut session = connect_and_authenticate(&self.config).await?;
        let mut results = Vec::with_capacity(message_ids.len());
        for message_id in message_ids {
            let status = session.stat(message_id).await?;
            results.push((message_id.clone(), status));
        }
        let _ = session.quit().await;
        Ok(results)
    }
}

impl NntpProber for TcpNntpProber {
    fn check_reachability<'a>(&'a self) -> BoxFuture<'a, Result<(), NntpError>> {
        Box::pin(self.run_reachability())
    }

    fn probe_articles<'a>(
        &'a self,
        message_ids: &'a [String],
    ) -> BoxFuture<'a, Result<ArticleProbeResults, NntpError>> {
        Box::pin(self.run_probe_articles(message_ids))
    }
}

enum NntpStream {
    Plain(TcpStream),
    Tls(Box<tokio_rustls::client::TlsStream<TcpStream>>),
}

impl AsyncRead for NntpStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        match &mut *self {
            Self::Plain(s) => Pin::new(s).poll_read(cx, buf),
            Self::Tls(s) => Pin::new(s.as_mut()).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for NntpStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        match &mut *self {
            Self::Plain(s) => Pin::new(s).poll_write(cx, buf),
            Self::Tls(s) => Pin::new(s.as_mut()).poll_write(cx, buf),
        }
    }

    fn poll_flush(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        match &mut *self {
            Self::Plain(s) => Pin::new(s).poll_flush(cx),
            Self::Tls(s) => Pin::new(s.as_mut()).poll_flush(cx),
        }
    }

    fn poll_shutdown(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        match &mut *self {
            Self::Plain(s) => Pin::new(s).poll_shutdown(cx),
            Self::Tls(s) => Pin::new(s.as_mut()).poll_shutdown(cx),
        }
    }
}

/// Stateful async NNTP client session over any `AsyncRead + AsyncWrite` transport.
pub struct NntpClient<S> {
    reader: BufReader<S>,
    command_timeout: Duration,
}

impl<S: AsyncRead + AsyncWrite + Unpin> NntpClient<S> {
    /// Wrap an already-connected stream and read the initial NNTP server greeting (`200`/`201`).
    pub async fn from_stream(stream: S, command_timeout: Duration) -> Result<Self, NntpError> {
        let mut client = Self {
            reader: BufReader::new(stream),
            command_timeout,
        };
        let (code, msg) = client.read_status_line().await?;
        match code {
            200 | 201 => Ok(client),
            _ => Err(NntpError::Protocol { code, message: msg }),
        }
    }

    /// Authenticate with RFC 4643 `AUTHINFO USER` and `AUTHINFO PASS`.
    pub async fn authenticate(&mut self, credentials: &NntpCredentials) -> Result<(), NntpError> {
        validate_command_token("username", &credentials.username)?;
        validate_command_token("password", credentials.password.expose())?;

        self.send_line(&format!("AUTHINFO USER {}", credentials.username))
            .await?;
        let (user_code, user_msg) = self.read_status_line().await?;
        match user_code {
            281 => return Ok(()),
            381 => {}
            _ => {
                return Err(NntpError::AuthFailed {
                    code: user_code,
                    message: user_msg,
                });
            }
        }

        self.send_line(&format!("AUTHINFO PASS {}", credentials.password.expose()))
            .await?;
        let (pass_code, pass_msg) = self.read_status_line().await?;
        match pass_code {
            281 => Ok(()),
            _ => Err(NntpError::AuthFailed {
                code: pass_code,
                message: pass_msg,
            }),
        }
    }

    /// Probe whether an article exists via `STAT <message-id>`.
    pub async fn stat(&mut self, message_id: &str) -> Result<ArticleStatus, NntpError> {
        let wrapped = format_message_id_arg(message_id)?;
        self.send_line(&format!("STAT {wrapped}")).await?;
        let (code, msg) = self.read_status_line().await?;
        match code {
            223 => Ok(ArticleStatus::Available),
            430 => Ok(ArticleStatus::NotFound),
            _ => Err(NntpError::Protocol { code, message: msg }),
        }
    }

    /// Gracefully end the NNTP session with `QUIT`.
    pub async fn quit(&mut self) -> Result<(), NntpError> {
        self.send_line("QUIT").await?;
        let (code, msg) = self.read_status_line().await?;
        match code {
            205 => Ok(()),
            _ => Err(NntpError::Protocol { code, message: msg }),
        }
    }

    async fn send_line(&mut self, line: &str) -> Result<(), NntpError> {
        let mut payload = Vec::with_capacity(line.len() + 2);
        payload.extend_from_slice(line.as_bytes());
        payload.extend_from_slice(b"\r\n");

        let fut = async {
            self.reader
                .get_mut()
                .write_all(&payload)
                .await
                .map_err(|err| NntpError::Io(err.to_string()))?;
            self.reader
                .get_mut()
                .flush()
                .await
                .map_err(|err| NntpError::Io(err.to_string()))
        };
        timeout(self.command_timeout, fut)
            .await
            .map_err(|_| NntpError::Timeout)?
    }

    async fn read_status_line(&mut self) -> Result<(u16, String), NntpError> {
        let mut line = String::new();
        let read_res = timeout(self.command_timeout, self.reader.read_line(&mut line))
            .await
            .map_err(|_| NntpError::Timeout)?
            .map_err(|err| NntpError::Io(err.to_string()))?;

        if read_res == 0 {
            return Err(NntpError::Io("unexpected EOF from NNTP server".into()));
        }

        parse_nntp_status_line(&line)
    }
}

/// Build the `rustls` TLS client configuration backed by `webpki-roots` and `aws-lc-rs`
/// (with post-quantum hybrid key exchange support).
pub fn build_tls_client_config() -> Result<ClientConfig, NntpError> {
    let root_store = RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    ClientConfig::builder_with_provider(Arc::new(rustls::crypto::aws_lc_rs::default_provider()))
        .with_safe_default_protocol_versions()
        .map_err(|err| NntpError::Tls(err.to_string()))?
        .with_root_certificates(root_store)
        .with_no_client_auth()
        .pipe(Ok)
}

trait PipeExt: Sized {
    fn pipe<T>(self, f: impl FnOnce(Self) -> T) -> T {
        f(self)
    }
}
impl<T> PipeExt for T {}

async fn connect_and_authenticate(
    config: &NntpServerConfig,
) -> Result<NntpClient<NntpStream>, NntpError> {
    if config.host.trim().is_empty() {
        return Err(NntpError::InvalidInput(
            "NNTP host must not be empty".into(),
        ));
    }

    let addr = format!("{}:{}", config.host.trim(), config.port);
    let tcp = timeout(config.connect_timeout, TcpStream::connect(&addr))
        .await
        .map_err(|_| NntpError::Timeout)?
        .map_err(|err| NntpError::Io(format!("failed connecting to {addr}: {err}")))?;

    let stream = if config.tls {
        let tls_cfg = build_tls_client_config()?;
        let connector = TlsConnector::from(Arc::new(tls_cfg));
        let server_name = ServerName::try_from(config.host.trim().to_owned())
            .map_err(|err| NntpError::Tls(format!("invalid TLS server name: {err}")))?;
        let tls_stream = timeout(config.connect_timeout, connector.connect(server_name, tcp))
            .await
            .map_err(|_| NntpError::Timeout)?
            .map_err(|err| NntpError::Tls(format!("TLS handshake failed: {err}")))?;
        NntpStream::Tls(Box::new(tls_stream))
    } else {
        NntpStream::Plain(tcp)
    };

    let mut client = NntpClient::from_stream(stream, config.command_timeout).await?;
    if let Some(creds) = &config.credentials {
        client.authenticate(creds).await?;
    }
    Ok(client)
}

fn validate_command_token(field: &str, value: &str) -> Result<(), NntpError> {
    if value.is_empty() {
        return Err(NntpError::InvalidInput(format!(
            "{field} must not be empty"
        )));
    }
    if value.bytes().any(|b| b == b'\r' || b == b'\n' || b == 0) {
        return Err(NntpError::InvalidInput(format!(
            "{field} contains forbidden control characters"
        )));
    }
    Ok(())
}

fn format_message_id_arg(raw: &str) -> Result<String, NntpError> {
    let trimmed = raw.trim();
    let stripped = trimmed.strip_prefix('<').unwrap_or(trimmed);
    let core = stripped.strip_suffix('>').unwrap_or(stripped).trim();
    if core.is_empty() {
        return Err(NntpError::InvalidInput(
            "message-id must not be empty".into(),
        ));
    }
    if core
        .bytes()
        .any(|b| b == b'\r' || b == b'\n' || b.is_ascii_whitespace() || b == b'<' || b == b'>')
    {
        return Err(NntpError::InvalidInput(
            "message-id contains illegal characters".into(),
        ));
    }
    Ok(format!("<{core}>"))
}

fn parse_nntp_status_line(line: &str) -> Result<(u16, String), NntpError> {
    let trimmed = line.trim_end_matches(['\r', '\n']);
    if trimmed.len() < 3 {
        return Err(NntpError::Protocol {
            code: 0,
            message: format!("malformed NNTP status line `{trimmed}`"),
        });
    }
    let code: u16 = trimmed[..3].parse().map_err(|_| NntpError::Protocol {
        code: 0,
        message: format!("non-numeric NNTP status code in `{trimmed}`"),
    })?;
    let msg = trimmed[3..].trim().to_owned();
    Ok((code, msg))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tls_config_builds_with_webpki_roots() {
        let cfg = build_tls_client_config();
        assert!(cfg.is_ok());
    }

    #[test]
    fn rejects_crlf_injection_in_message_id() {
        assert!(format_message_id_arg("good@example.invalid").is_ok());
        assert_eq!(
            format_message_id_arg("<wrapped@example.invalid>").expect("valid"),
            "<wrapped@example.invalid>"
        );
        assert!(format_message_id_arg("bad\r\nQUIT").is_err());
        assert!(format_message_id_arg("").is_err());
    }
}
