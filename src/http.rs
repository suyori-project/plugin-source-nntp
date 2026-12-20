//! HTTP single-range delivery. The first verified chunk precedes any success response.

use crate::{
    NntpError,
    media::Cursor,
    session::{Registry, Session},
    upstream::Upstream,
};
use bytes::Bytes;
use futures_util::stream;
use std::{ops::Range, sync::Arc, time::Duration};
use suyori_plugin_sdk::axum::{
    Router,
    body::Body,
    extract::{Path, RawQuery, State},
    http::{HeaderMap, Method, StatusCode, header::*},
    response::{IntoResponse, Response},
    routing::get,
};
use tokio::sync::mpsc;

#[derive(Clone)]
struct StateData {
    registry: Arc<Registry>,
    upstream: Arc<Upstream>,
}

pub(crate) fn routes(registry: Arc<Registry>, upstream: Arc<Upstream>) -> Router {
    Router::new()
        .route("/streams/{id}", get(serve).options(options))
        .with_state(StateData { registry, upstream })
}

async fn options() -> impl IntoResponse {
    (
        StatusCode::NO_CONTENT,
        [
            (ACCESS_CONTROL_ALLOW_ORIGIN, "*"),
            (ACCESS_CONTROL_ALLOW_METHODS, "GET, HEAD, OPTIONS"),
            (ACCESS_CONTROL_ALLOW_HEADERS, "Range, If-Range"),
        ],
    )
}

async fn serve(
    State(state): State<StateData>,
    Path(id): Path<String>,
    RawQuery(query): RawQuery,
    method: Method,
    headers: HeaderMap,
) -> Response {
    let Some(session) = state
        .registry
        .authorize(&id, &query.unwrap_or_default())
        .await
    else {
        return StatusCode::FORBIDDEN.into_response();
    };
    let total = session.media.size;
    let mime = content_type(&session.media.name);
    let mut response = Response::builder()
        .header(ACCEPT_RANGES, "bytes")
        .header(CACHE_CONTROL, "private, no-store, no-transform")
        .header(REFERRER_POLICY, "no-referrer")
        .header(X_CONTENT_TYPE_OPTIONS, "nosniff")
        .header(ACCESS_CONTROL_ALLOW_ORIGIN, "*")
        .header(
            ACCESS_CONTROL_EXPOSE_HEADERS,
            "Accept-Ranges, Content-Range, Content-Length",
        );
    let range = if method == Method::GET
        && !headers.contains_key(IF_RANGE)
        && headers.contains_key(RANGE)
    {
        let mut values = headers.get_all(RANGE).iter();
        let request = values
            .next()
            .and_then(|s| s.to_str().ok())
            .filter(|_| values.next().is_none())
            .and_then(|v| parse_range(v, total));
        let Some(range) = request else {
            return response
                .status(StatusCode::RANGE_NOT_SATISFIABLE)
                .header(CONTENT_RANGE, format!("bytes */{total}"))
                .body(Body::empty())
                .unwrap_or_else(internal);
        };
        response = response.status(StatusCode::PARTIAL_CONTENT).header(
            CONTENT_RANGE,
            format!("bytes {}-{}/{total}", range.start, range.end - 1),
        );
        range
    } else {
        0..total
    };
    response = response
        .header(CONTENT_TYPE, mime)
        .header(CONTENT_LENGTH, range.end - range.start);
    let body = if method == Method::HEAD {
        Body::empty()
    } else {
        match transfer(session, state.upstream, Cursor::new(range)).await {
            Ok(body) => body,
            Err(NntpError::Busy) => {
                return (StatusCode::SERVICE_UNAVAILABLE, [(RETRY_AFTER, "5")]).into_response();
            }
            Err(NntpError::Timeout) => return StatusCode::GATEWAY_TIMEOUT.into_response(),
            Err(_) => return StatusCode::BAD_GATEWAY.into_response(),
        }
    };
    response.body(body).unwrap_or_else(internal)
}

fn internal<T>(_: T) -> Response {
    StatusCode::INTERNAL_SERVER_ERROR.into_response()
}

async fn transfer(
    session: Arc<Session>,
    upstream: Arc<Upstream>,
    mut cursor: Cursor,
) -> Result<Body, NntpError> {
    let (sender, mut receiver) = mpsc::channel::<Result<Bytes, NntpError>>(1);
    let stop = session.stop.clone();
    tokio::spawn(async move {
        let produce = async {
            let mut reader = upstream.open().await?;
            while !cursor.range.is_empty() {
                let chunk = cursor.read(&session.media, &mut reader).await?;
                // A paused player cannot retain an upstream slot indefinitely.
                if !matches!(
                    tokio::time::timeout(Duration::from_secs(30), sender.send(Ok(chunk))).await,
                    Ok(Ok(()))
                ) {
                    return Ok(());
                }
            }
            reader.close().await;
            Ok::<_, NntpError>(())
        };
        tokio::select! {
            biased;
            _ = session.stop.cancelled() => {},
            _ = sender.closed() => {},
            result = produce => {
                if let Err(error) = result {
                    let _ = tokio::time::timeout(Duration::from_secs(1), sender.send(Err(error))).await;
                }
            }
        }
    });
    let first = receiver.recv().await.ok_or(NntpError::Missing)??;
    let body = stream::unfold(
        (Some(first), receiver, stop),
        |(first, mut rx, stop)| async move {
            let next = match first {
                Some(bytes) => Ok(bytes),
                None => rx.recv().await?,
            };
            if stop.is_cancelled() {
                return None;
            }
            Some((next, (None, rx, stop)))
        },
    );
    Ok(Body::from_stream(body))
}

fn parse_range(raw: &str, total: u64) -> Option<Range<u64>> {
    let (unit, value) = raw.split_once('=')?;
    if !unit.eq_ignore_ascii_case("bytes") || total == 0 {
        return None;
    }
    let (start, end) = value.split_once('-')?;
    let number = |s: &str| {
        s.bytes()
            .all(|b| b.is_ascii_digit())
            .then(|| s.parse::<u64>().ok())
            .flatten()
    };
    if start.is_empty() {
        let suffix = number(end)?;
        return (suffix > 0).then_some(total.saturating_sub(suffix)..total);
    }
    let start = number(start)?;
    let end = if end.is_empty() {
        total
    } else {
        number(end)?.saturating_add(1).min(total)
    };
    (start < end).then_some(start..end)
}

fn content_type(name: &str) -> &'static str {
    match name
        .rsplit('.')
        .next()
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("mkv") => "video/x-matroska",
        Some("mp4" | "m4v") => "video/mp4",
        Some("webm") => "video/webm",
        Some("ts" | "m2ts" | "mts") => "video/mp2t",
        Some("mov") => "video/quicktime",
        Some("avi") => "video/x-msvideo",
        Some("wmv") => "video/x-ms-wmv",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use super::parse_range;

    #[test]
    fn single_open_and_suffix_ranges() {
        for (request, expected) in [
            ("bytes=0-0", 0..1),
            ("bytes=8-", 8..10),
            ("bytes=5-100", 5..10),
            ("bytes=-3", 7..10),
            ("Bytes=-50", 0..10),
            ("bytes=0-18446744073709551615", 0..10),
        ] {
            assert_eq!(parse_range(request, 10), Some(expected));
        }
        for request in [
            "bytes=10-",
            "bytes=-0",
            "bytes=-",
            "bytes=3-2",
            "bytes=0-1,3-4",
            "bytes=+2-4",
            "items=0-1",
        ] {
            assert_eq!(parse_range(request, 10), None);
        }
    }
}
