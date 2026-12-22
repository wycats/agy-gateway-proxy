use super::response::ResponsesToGeminiSse;
use crate::{
    auth::KeyResolver,
    sse::{
        SSE_HEARTBEAT_FRAME, agy_error_json, agy_sse_error_frame, extract_upstream_error_message,
        format_error_chain,
    },
};
use axum::{
    body::Body,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use bytes::Bytes;
use futures_util::Stream;
use std::{
    future::Future,
    pin::Pin,
    task::{Context, Poll},
    time::{Duration, Instant},
};
use tokio::sync::mpsc;
use tracing::{debug, error, warn};

const ERROR_BODY_READ_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_ERROR_BODY_BYTES: usize = 256 * 1024;

#[derive(Clone, Copy)]
pub struct StreamConfig {
    pub early_sse_delay: Option<Duration>,
    pub heartbeat_interval: Duration,
    pub upstream_idle_timeout: Option<Duration>,
}

pub struct MpscByteStream(pub mpsc::Receiver<Result<Bytes, std::io::Error>>);

impl Stream for MpscByteStream {
    type Item = Result<Bytes, std::io::Error>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.0.poll_recv(cx)
    }
}

pub fn json_error_response(status: StatusCode, message: &str) -> Response {
    (
        status,
        [(http::header::CONTENT_TYPE, "application/json")],
        agy_error_json(status.as_u16(), message),
    )
        .into_response()
}

pub async fn check_upstream_response(
    model: &str,
    keys: &KeyResolver,
    used_cached_key: bool,
    result: reqwest::Result<reqwest::Response>,
) -> Result<reqwest::Response, (StatusCode, String)> {
    let mut response = result.map_err(|err| {
        let status = if err.is_timeout() {
            StatusCode::GATEWAY_TIMEOUT
        } else {
            StatusCode::BAD_GATEWAY
        };
        error!(
            model = %model,
            status = status.as_u16(),
            cause = %format_error_chain(&err),
            "upstream request error"
        );
        (status, "Gateway request failed".to_string())
    })?;
    let status = response.status();
    if status.is_success() {
        return Ok(response);
    }
    if status == StatusCode::UNAUTHORIZED && used_cached_key {
        warn!(model = %model, "upstream returned 401; invalidating cached API key");
        keys.invalidate().await;
    }
    let mut body = Vec::new();
    let _ = tokio::time::timeout(ERROR_BODY_READ_TIMEOUT, async {
        while body.len() < MAX_ERROR_BODY_BYTES
            && let Ok(Some(chunk)) = response.chunk().await
        {
            body.extend_from_slice(&chunk[..chunk.len().min(MAX_ERROR_BODY_BYTES - body.len())]);
        }
    })
    .await;
    let message = extract_upstream_error_message(status, &body);
    warn!(
        model = %model,
        status = status.as_u16(),
        message = %message,
        "upstream returned error status"
    );
    Err((status, message))
}

struct Downstream {
    tx: mpsc::Sender<Result<Bytes, std::io::Error>>,
    idle: Duration,
    upstream_idle_timeout: Option<Duration>,
    deadline: tokio::time::Instant,
    model: String,
    started_at: Instant,
}

enum WaitOutcome<T> {
    Ready(T),
    Closed,
    UpstreamTimedOut,
}

impl Downstream {
    async fn write(&mut self, frame: Bytes) -> Option<()> {
        self.tx.send(Ok(frame)).await.ok()?;
        self.deadline = tokio::time::Instant::now() + self.idle;
        Some(())
    }

    // A single deadline spans header wait and all body reads. Only downstream
    // writes reset it, even when Gateway is continuously sending tool arguments.
    // During body reads (`enforce_upstream_timeout = true`), a separate silence
    // ceiling cuts off a genuinely stalled upstream instead of heartbeating forever.
    async fn wait<T>(
        &mut self,
        upstream: impl Future<Output = T>,
        enforce_upstream_timeout: bool,
    ) -> WaitOutcome<T> {
        tokio::pin!(upstream);
        let upstream_deadline = enforce_upstream_timeout
            .then_some(self.upstream_idle_timeout)
            .flatten()
            .map(|d| tokio::time::Instant::now() + d);
        loop {
            let cutoff = async {
                match upstream_deadline {
                    Some(d) => tokio::time::sleep_until(d).await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                biased;
                _ = self.tx.closed() => return WaitOutcome::Closed,
                _ = cutoff => return WaitOutcome::UpstreamTimedOut,
                _ = tokio::time::sleep_until(self.deadline) => {
                    if self.write(Bytes::from_static(SSE_HEARTBEAT_FRAME)).await.is_none() {
                        return WaitOutcome::Closed;
                    }
                }
                result = &mut upstream => return WaitOutcome::Ready(result),
            }
        }
    }

    async fn pump(&mut self, mut response: reqwest::Response) -> Option<()> {
        if !response
            .headers()
            .get(http::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.starts_with("text/event-stream"))
        {
            warn!(model = %self.model, "Gemini upstream returned non-SSE content-type");
            return self
                .write(agy_sse_error_frame(502, "Expected a Responses SSE stream"))
                .await;
        }
        let mut translator = ResponsesToGeminiSse::default();
        while !translator.done() {
            let frames = match self.wait(response.chunk(), true).await {
                WaitOutcome::Ready(Ok(Some(chunk))) => translator.push(&chunk),
                WaitOutcome::Ready(Ok(None)) => {
                    warn!(
                        model = %self.model,
                        elapsed_ms = self.started_at.elapsed().as_millis() as u64,
                        "Gemini upstream EOF without terminal event"
                    );
                    translator
                        .fail("Gateway stream ended without a terminal Responses event")
                        .into_iter()
                        .collect()
                }
                WaitOutcome::Ready(Err(err)) => {
                    error!(
                        model = %self.model,
                        elapsed_ms = self.started_at.elapsed().as_millis() as u64,
                        cause = %format_error_chain(&err),
                        "Gemini upstream read error"
                    );
                    translator
                        .fail("Gateway stream read failed")
                        .into_iter()
                        .collect()
                }
                WaitOutcome::UpstreamTimedOut => {
                    warn!(
                        model = %self.model,
                        timeout_secs = self.upstream_idle_timeout.unwrap_or_default().as_secs(),
                        elapsed_ms = self.started_at.elapsed().as_millis() as u64,
                        "Gemini upstream idle timeout -> emitting 504"
                    );
                    return self
                        .write(agy_sse_error_frame(
                            504,
                            "Upstream Responses stream timed out waiting for data",
                        ))
                        .await;
                }
                WaitOutcome::Closed => {
                    debug!(
                        model = %self.model,
                        elapsed_ms = self.started_at.elapsed().as_millis() as u64,
                        "downstream closed Gemini stream"
                    );
                    return None;
                }
            };
            for frame in frames {
                self.write(frame).await?;
            }
        }
        debug!(
            model = %self.model,
            elapsed_ms = self.started_at.elapsed().as_millis() as u64,
            "completed Gemini SSE stream"
        );
        Some(())
    }
}

pub async fn stream_gemini_response(
    model: String,
    keys: KeyResolver,
    used_cached_key: bool,
    builder: reqwest::RequestBuilder,
    config: StreamConfig,
) -> Response {
    let started_at = Instant::now();
    // Race headers only: a prompt HTTP failure keeps its status even if its body is slow.
    let mut send = Box::pin(
        builder
            .header(http::header::ACCEPT, "text/event-stream")
            .send(),
    );
    let ready = match config.early_sse_delay {
        None => Some((&mut send).await),
        Some(delay) => tokio::time::timeout(delay, &mut send).await.ok(),
    };
    let response = match ready {
        Some(result) => match check_upstream_response(&model, &keys, used_cached_key, result).await
        {
            Ok(response) => Some(response),
            Err((status, message)) => return json_error_response(status, &message),
        },
        None => None,
    };
    let (tx, rx) = mpsc::channel(4);
    let mut downstream = Downstream {
        tx,
        idle: config.heartbeat_interval,
        upstream_idle_timeout: config.upstream_idle_timeout,
        deadline: tokio::time::Instant::now() + config.heartbeat_interval,
        model: model.clone(),
        started_at,
    };
    let mut builder = Response::builder()
        .header(http::header::CONTENT_TYPE, "text/event-stream")
        .header(http::header::CACHE_CONTROL, "no-cache, no-transform");
    if response.is_none() {
        warn!(
            model = %model,
            delay_secs = config.early_sse_delay.unwrap_or_default().as_secs(),
            "early SSE commit for Gemini stream"
        );
        builder = builder.header("x-agy-proxy-early-sse", "true");
        downstream
            .write(Bytes::from_static(SSE_HEARTBEAT_FRAME))
            .await;
    }
    tokio::spawn(async move {
        let response = match response {
            Some(response) => response,
            None => match downstream
                .wait(
                    async {
                        check_upstream_response(&model, &keys, used_cached_key, send.await).await
                    },
                    false,
                )
                .await
            {
                WaitOutcome::Ready(Ok(response)) => response,
                WaitOutcome::Ready(Err((status, message))) => {
                    warn!(
                        model = %model,
                        status = status.as_u16(),
                        elapsed_ms = started_at.elapsed().as_millis() as u64,
                        "late Gemini upstream HTTP error -> emitting raw JSON error"
                    );
                    return downstream
                        .write(agy_sse_error_frame(status.as_u16(), &message))
                        .await;
                }
                WaitOutcome::Closed | WaitOutcome::UpstreamTimedOut => return None,
            },
        };
        downstream.pump(response).await
    });
    builder
        .body(Body::from_stream(MpscByteStream(rx)))
        .expect("static SSE headers are valid")
}
