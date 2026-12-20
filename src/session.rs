//! Ephemeral, mount-local capability URLs. Restart, expiry and early release all revoke access.

use crate::{NntpSourceError, media::Media};
use aws_lc_rs::{hmac, rand::SystemRandom};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use suyori_contracts::connectrpc::ConnectError;
use tokio::sync::{Mutex, OwnedSemaphorePermit, Semaphore};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

const MAX_SESSIONS: usize = 16;
const INDEX_BUDGET: usize = 64 * 1024 * 1024;

pub(crate) struct Session {
    pub media: Media,
    pub stop: CancellationToken,
    expires: i64,
    _budget: OwnedSemaphorePermit,
}

pub(crate) struct Ticket {
    pub id: String,
    pub url: String,
    pub expires: i64,
}

pub(crate) struct Registry {
    key: hmac::Key,
    sessions: Mutex<HashMap<String, Arc<Session>>>,
    budget: Arc<Semaphore>,
}

impl Registry {
    pub(crate) fn new() -> Result<Arc<Self>, NntpSourceError> {
        let key = hmac::Key::generate(hmac::HMAC_SHA256, &SystemRandom::new())
            .map_err(|_| NntpSourceError::Signing)?;
        Ok(Arc::new(Self {
            key,
            sessions: Mutex::new(HashMap::new()),
            budget: Arc::new(Semaphore::new(INDEX_BUDGET)),
        }))
    }

    pub(crate) async fn issue(
        self: &Arc<Self>,
        base: &str,
        ttl: Duration,
        media: Media,
    ) -> Result<Ticket, ConnectError> {
        let busy = || ConnectError::resource_exhausted("NNTP stream capacity reached");
        let mut sessions = self.sessions.lock().await;
        if sessions.len() >= MAX_SESSIONS {
            return Err(busy());
        }
        let n = u32::try_from(media.index_bytes()).map_err(|_| busy())?;
        let budget = self
            .budget
            .clone()
            .try_acquire_many_owned(n)
            .map_err(|_| busy())?;
        let stop = CancellationToken::new();
        let id = Uuid::new_v4().to_string();
        let deadline = now().saturating_add(ttl).as_secs();
        let expires =
            i64::try_from(deadline).map_err(|_| ConnectError::internal("invalid system time"))?;
        let valid_for = Duration::from_secs(deadline).saturating_sub(now());
        let signature = hmac::sign(&self.key, signed(&id, expires).as_bytes());
        let url = format!(
            "{base}/{id}?exp={expires}&sig={}",
            URL_SAFE_NO_PAD.encode(signature.as_ref())
        );
        sessions.insert(
            id.clone(),
            Arc::new(Session {
                media,
                expires,
                stop: stop.clone(),
                _budget: budget,
            }),
        );
        let weak = Arc::downgrade(self);
        let key = id.clone();
        tokio::spawn(async move {
            tokio::select! {
                _ = stop.cancelled() => {}
                _ = tokio::time::sleep(valid_for) => {
                    if let Some(state) = weak.upgrade() {
                        state.release(&key).await;
                    }
                }
            }
        });
        Ok(Ticket { id, url, expires })
    }

    pub(crate) async fn authorize(&self, id: &str, query: &str) -> Option<Arc<Session>> {
        if id.len() != 36 || query.len() > 100 {
            return None;
        }
        let (expiry, signature) = query.strip_prefix("exp=")?.split_once("&sig=")?;
        let expires = expiry.parse::<i64>().ok()?;
        if expires <= now().as_secs() as i64 || expires.to_string() != expiry {
            return None;
        }
        let tag = URL_SAFE_NO_PAD.decode(signature).ok()?;
        hmac::verify(&self.key, signed(id, expires).as_bytes(), &tag).ok()?;
        self.sessions
            .lock()
            .await
            .get(id)
            .filter(|s| s.expires == expires)
            .cloned()
    }

    pub(crate) async fn release(&self, id: &str) {
        if let Some(session) = self.sessions.lock().await.remove(id) {
            session.stop.cancel();
        }
    }

    pub(crate) fn retained_bytes(&self) -> usize {
        INDEX_BUDGET - self.budget.available_permits()
    }

    pub(crate) async fn count(&self) -> usize {
        self.sessions.lock().await.len()
    }
}

impl Drop for Registry {
    fn drop(&mut self) {
        for session in self.sessions.get_mut().values() {
            session.stop.cancel();
        }
    }
}

fn now() -> Duration {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
}

fn signed(id: &str, expires: i64) -> String {
    format!("nntp-stream-v1\n{id}\n{expires}")
}
