//! Bound upstream usage per mount. One connection per active reader, never per segment.

use crate::{ArticleStatus, NntpError, NntpServerConfig, nntp, yenc};
use std::{sync::Arc, time::Duration};
use tokio::sync::{Mutex, OwnedSemaphorePermit, Semaphore};
use tokio::time::Instant;

const MAX_READERS: usize = 6;

#[derive(Default)]
struct Failures {
    consecutive: u8,
    retry_at: Option<Instant>,
}

pub(crate) struct Upstream {
    server: NntpServerConfig,
    slots: Arc<Semaphore>,
    failures: Mutex<Failures>,
}

impl Upstream {
    pub(crate) fn new(server: NntpServerConfig) -> Arc<Self> {
        Arc::new(Self {
            server,
            slots: Arc::new(Semaphore::new(MAX_READERS)),
            failures: Mutex::default(),
        })
    }

    pub(crate) async fn open(self: &Arc<Self>) -> Result<Reader, NntpError> {
        let permit = self
            .slots
            .clone()
            .try_acquire_owned()
            .map_err(|_| NntpError::Busy)?;
        {
            let mut failures = self.failures.lock().await;
            if let Some(retry) = failures.retry_at {
                if retry > Instant::now() {
                    return Err(NntpError::Busy);
                }
                // Allow one half-open probe. A cancelled probe cannot wedge the breaker.
                failures.retry_at = Some(Instant::now() + Duration::from_secs(5));
            }
        }
        let conn = match nntp::connect(&self.server).await {
            Ok(conn) => conn,
            Err(e) => return self.record(Err(e)).await,
        };
        Ok(Reader {
            conn,
            upstream: self.clone(),
            _permit: permit,
        })
    }

    pub(crate) async fn check(&self) -> Result<(), NntpError> {
        let _slot = self.slots.try_acquire().map_err(|_| NntpError::Busy)?;
        let result = async {
            // A health request is also a bounded recovery probe.
            let mut conn = nntp::connect(&self.server).await?;
            conn.quit().await
        }
        .await;
        self.record(result).await
    }

    async fn record<T>(&self, result: Result<T, NntpError>) -> Result<T, NntpError> {
        let mut failures = self.failures.lock().await;
        match &result {
            Ok(_)
            | Err(NntpError::Missing | NntpError::InvalidArticle | NntpError::InvalidInput) => {
                *failures = Failures::default();
            }
            Err(_) => {
                failures.consecutive = failures.consecutive.saturating_add(1);
                if failures.consecutive >= 3 {
                    failures.retry_at = Some(Instant::now() + Duration::from_secs(5));
                }
            }
        }
        result
    }
}

pub(crate) struct Reader {
    conn: nntp::Connection,
    upstream: Arc<Upstream>,
    _permit: OwnedSemaphorePermit,
}

impl Reader {
    pub(crate) async fn probe(&mut self, ids: &[String]) -> Result<bool, NntpError> {
        for id in ids {
            if self.upstream.record(self.conn.stat(id).await).await? != ArticleStatus::Available {
                return Ok(false);
            }
        }
        Ok(!ids.is_empty())
    }

    pub(crate) async fn fetch(
        &mut self,
        ids: &[String],
        index: usize,
    ) -> Result<yenc::Part, NntpError> {
        let id = ids.get(index).ok_or(NntpError::InvalidArticle)?;
        let wire = self.upstream.record(self.conn.body(id).await).await?;
        yenc::decode(&wire, index, ids.len())
    }

    pub(crate) async fn close(mut self) {
        // A completed RPC may have had only an authenticated reachability
        // check, without any STAT or BODY that could clear a half-open circuit.
        let _ = self.upstream.record(self.conn.quit().await).await;
    }
}
