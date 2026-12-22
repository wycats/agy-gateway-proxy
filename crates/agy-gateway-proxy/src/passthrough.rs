use crate::{AppState, is_hop_by_hop, sse::format_error_chain};
use axum::{
    Json,
    body::Body,
    extract::Request,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use futures_util::TryStreamExt;
use serde_json::json;
use std::time::Instant;
use tracing::{debug, error, warn};

/// Transparent streaming reverse proxy for non-Gemini paths (e.g. GET /v1/models,
/// POST /v1/responses). Streams request and response bodies untouched without
/// buffering or JSON rewriting.
pub async fn handle(state: &AppState, req: Request) -> Response {
    let started_at = Instant::now();
    let method = req.method().clone();
    let path_and_query = req
        .uri()
        .path_and_query()
        .map(|pq| pq.as_str())
        .unwrap_or("/")
        .to_string();
    let upstream_uri = format!("{}{}", state.upstream_url, path_and_query);

    let prepared = state
        .upstream_request(method.clone(), &upstream_uri, req.headers(), |_| false)
        .await;
    let body_stream = req
        .into_body()
        .into_data_stream()
        .map_err(std::io::Error::other);
    let upstream_resp = match prepared
        .builder
        .body(reqwest::Body::wrap_stream(body_stream))
        .send()
        .await
    {
        Ok(resp) => resp,
        Err(err) => {
            let cause = format_error_chain(&err);
            error!(
                method = %method,
                path = %path_and_query,
                cause = %cause,
                "upstream passthrough error"
            );
            return (
                StatusCode::BAD_GATEWAY,
                Json(json!({
                    "error": {
                        "message": format!("upstream gateway request failed: {cause}"),
                        "type": "upstream_error"
                    }
                })),
            )
                .into_response();
        }
    };

    let status = upstream_resp.status();
    if status == StatusCode::UNAUTHORIZED && prepared.used_cached_key {
        warn!(
            method = %method,
            path = %path_and_query,
            "upstream passthrough returned 401; invalidating cached API key"
        );
        state.keys.invalidate().await;
    }
    debug!(
        method = %method,
        path = %path_and_query,
        status = status.as_u16(),
        elapsed_ms = started_at.elapsed().as_millis() as u64,
        "completed passthrough response headers"
    );

    let mut response_builder = Response::builder().status(status);
    for (name, value) in upstream_resp.headers() {
        if is_hop_by_hop(name) || name == http::header::CONTENT_ENCODING {
            continue;
        }
        response_builder = response_builder.header(name, value);
    }

    let stream = upstream_resp
        .bytes_stream()
        .map_err(std::io::Error::other);
    response_builder
        .body(Body::from_stream(stream))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}
