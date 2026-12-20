//! A small, bounded RFC 3977 NNTP client. Article data stays binary.

mod transport;
pub(crate) use transport::{Connection, connect};
pub use transport::{
    DEFAULT_NNTP_TLS_PORT, NntpCredentials, NntpServerConfig, build_tls_client_config,
};

use std::time::Duration;

use thiserror::Error;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::time::timeout;

/// NNTP failures deliberately omit status texts, article IDs and credentials.
#[derive(Debug, Error)]
pub enum NntpError {
    /// File references or command arguments were invalid.
    #[error("invalid NNTP settings or argument")]
    InvalidInput,
    /// Operation exceeded the configured connection or response budget.
    #[error("NNTP operation timed out")]
    Timeout,
    /// Underlying network I/O failed.
    #[error("NNTP I/O error")]
    Io(#[from] std::io::Error),
    /// TLS setup or certificate verification failed.
    #[error("NNTP TLS setup or handshake failed")]
    Tls,
    /// Authentication rejected by the NNTP server.
    #[error("NNTP authentication failed ({0})")]
    AuthFailed(u16),
    /// Unexpected or malformed protocol response (0 for a malformed status).
    #[error("unexpected NNTP response ({0})")]
    Protocol(u16),
    /// Requested article is not available.
    #[error("article not found")]
    Missing,
    /// A line or article exceeded the resource limit.
    #[error("NNTP response too large")]
    Limit,
    /// Bounded upstream capacity or outage cooldown.
    #[error("NNTP capacity unavailable")]
    Busy,
    /// Decoded content failed validation.
    #[error("invalid or unsupported article data")]
    InvalidArticle,
}

/// Result of an NNTP STAT probe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArticleStatus {
    /// Server returned 223.
    Available,
    /// Server returned 430.
    NotFound,
}

/// Stateful connection for a single reader. Discard the client after any failed operation.
pub struct NntpClient<S> {
    reader: BufReader<S>,
    command_timeout: Duration,
}

impl<S: AsyncRead + AsyncWrite + Unpin> NntpClient<S> {
    /// Read an initial 200 or 201 greeting.
    pub async fn from_stream(stream: S, command_timeout: Duration) -> Result<Self, NntpError> {
        let mut client = Self {
            reader: BufReader::new(stream),
            command_timeout,
        };
        match client.status(None).await? {
            200 | 201 => Ok(client),
            code => Err(NntpError::Protocol(code)),
        }
    }

    /// Authenticate using RFC 4643 AUTHINFO over the TLS transport.
    async fn authenticate(&mut self, credentials: &NntpCredentials) -> Result<(), NntpError> {
        self.send("AUTHINFO USER", credentials.username.expose())
            .await?;
        match self.status(None).await? {
            281 => return Ok(()),
            381 => {}
            code => return Err(NntpError::AuthFailed(code)),
        }
        self.send("AUTHINFO PASS", credentials.password.expose())
            .await?;
        match self.status(None).await? {
            281 => Ok(()),
            code => Err(NntpError::AuthFailed(code)),
        }
    }

    /// Probe whether an article exists via STAT.
    pub async fn stat(&mut self, message_id: &str) -> Result<ArticleStatus, NntpError> {
        let id = format!("<{}>", normalize_id(message_id)?);
        self.send("STAT", &id).await?;
        match self.status(Some(&id)).await? {
            223 => Ok(ArticleStatus::Available),
            430 => Ok(ArticleStatus::NotFound),
            code => Err(NntpError::Protocol(code)),
        }
    }

    /// Fetch a binary body. If BODY is unsupported, use ARTICLE and discard headers.
    /// Remove NNTP dot stuffing, preserve CRLF, and cap the complete transfer.
    pub async fn body(&mut self, message_id: &str) -> Result<Vec<u8>, NntpError> {
        let id = format!("<{}>", normalize_id(message_id)?);
        self.send("BODY", &id).await?;
        let headers = match self.status(Some(&id)).await? {
            222 => false,
            500 | 501 => {
                self.send("ARTICLE", &id).await?;
                match self.status(Some(&id)).await? {
                    220 => true,
                    430 => return Err(NntpError::Missing),
                    code => return Err(NntpError::Protocol(code)),
                }
            }
            430 => return Err(NntpError::Missing),
            code => return Err(NntpError::Protocol(code)),
        };
        timeout(self.command_timeout, self.multiline(headers))
            .await
            .map_err(|_| NntpError::Timeout)?
    }

    async fn multiline(&mut self, mut headers: bool) -> Result<Vec<u8>, NntpError> {
        const MAX_TRANSFER: usize = 5 * 1024 * 1024;
        let mut body = Vec::new();
        let mut line = Vec::new();
        let mut used = 0;
        loop {
            self.line(&mut line, 4096).await?;
            used += line.len();
            if used > MAX_TRANSFER || (headers && used > 64 * 1024) {
                return Err(NntpError::Limit);
            }
            if line == b".\r\n" {
                return if headers || body.is_empty() {
                    Err(NntpError::InvalidArticle)
                } else {
                    Ok(body)
                };
            }
            if headers {
                headers = line != b"\r\n";
            } else {
                body.extend_from_slice(line.strip_prefix(b".").unwrap_or(&line));
            }
        }
    }

    /// Gracefully end this session.
    pub async fn quit(&mut self) -> Result<(), NntpError> {
        self.send("QUIT", "").await?;
        match self.status(None).await? {
            205 => Ok(()),
            code => Err(NntpError::Protocol(code)),
        }
    }

    async fn send(&mut self, command: &str, arg: &str) -> Result<(), NntpError> {
        let stream = self.reader.get_mut();
        timeout(self.command_timeout, async {
            stream.write_all(command.as_bytes()).await?;
            if !arg.is_empty() {
                stream.write_all(b" ").await?;
                stream.write_all(arg.as_bytes()).await?;
            }
            stream.write_all(b"\r\n").await?;
            stream.flush().await
        })
        .await
        .map_err(|_| NntpError::Timeout)??;
        Ok(())
    }

    async fn line(&mut self, line: &mut Vec<u8>, limit: u64) -> Result<(), NntpError> {
        line.clear();
        let n = (&mut self.reader)
            .take(limit + 1)
            .read_until(b'\n', line)
            .await?;
        if n as u64 > limit {
            return Err(NntpError::Limit);
        }
        if !line.ends_with(b"\r\n") {
            return Err(NntpError::Protocol(0));
        }
        Ok(())
    }

    async fn status(&mut self, id: Option<&str>) -> Result<u16, NntpError> {
        let mut line = Vec::new();
        timeout(self.command_timeout, self.line(&mut line, 512))
            .await
            .map_err(|_| NntpError::Timeout)??;
        let status = &line[..line.len() - 2];
        if status.len() < 3
            || status.get(3).is_some_and(|b| *b != b' ')
            || !status[..3].iter().all(u8::is_ascii_digit)
        {
            return Err(NntpError::Protocol(0));
        }
        let code = u16::from(status[0] - b'0') * 100
            + u16::from(status[1] - b'0') * 10
            + u16::from(status[2] - b'0');
        if let Some(id) = id
            && matches!(code, 220 | 222 | 223)
        {
            let mut fields = status
                .split(u8::is_ascii_whitespace)
                .filter(|field| !field.is_empty());
            if !fields
                .nth(1)
                .is_some_and(|number| number.iter().all(u8::is_ascii_digit))
                || fields.next() != Some(id.as_bytes())
            {
                return Err(NntpError::Protocol(0));
            }
        }
        Ok(code)
    }
}

pub(crate) fn normalize_id(raw: &str) -> Result<&str, NntpError> {
    let id = raw
        .strip_prefix('<')
        .and_then(|s| s.strip_suffix('>'))
        .unwrap_or(raw);
    if !(1..=248).contains(&id.len())
        || id
            .bytes()
            .any(|b| !b.is_ascii_graphic() || matches!(b, b'<' | b'>'))
    {
        return Err(NntpError::InvalidInput);
    }
    Ok(id)
}

#[cfg(test)]
mod tests;
