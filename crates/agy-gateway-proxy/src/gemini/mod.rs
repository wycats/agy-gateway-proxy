#[cfg(test)]
mod http_tests;
mod request;
mod response;
pub mod stream;
#[cfg(test)]
mod tests;

use crate::{AppState, auth::KeyResolver};
use axum::{
    Json,
    body::Body,
    http::{HeaderMap, HeaderName, Method, StatusCode},
    response::{IntoResponse, Response},
};
use base64::{Engine, engine::general_purpose::STANDARD};
#[cfg(test)]
use bytes::Bytes;
pub use request::gemini_to_responses_request;
#[cfg(test)]
use response::ResponsesToGeminiSse;
use response::{ResponseError, responses_to_gemini_unary};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{collections::HashSet, time::Instant};
pub use stream::{StreamConfig, json_error_response};
use stream::{check_upstream_response, stream_gemini_response};
use tracing::{debug, warn};

#[derive(Debug, PartialEq)]
pub enum Route {
    Ack,
    Generate { model: String, streaming: bool },
}

pub fn parse_gemini_route(method: &Method, path: &str) -> Result<Option<Route>, &'static str> {
    if method != Method::POST {
        return Ok(None);
    }
    if let Some(action) = path.strip_prefix("/v1beta:") {
        return match action {
            "fetchDefaultConfig"
            | "recordCodeAssistMetrics"
            | "loadCodeAssist"
            | "recordCodeAssistTelemetry" => Ok(Some(Route::Ack)),
            _ => Err("Unsupported Gemini action"),
        };
    }
    let invalid = "Malformed Gemini model path";
    let (tail, publisher) = if let Some(tail) = path.strip_prefix("/v1beta/models/") {
        (tail, None)
    } else if let Some(rest) = path.strip_prefix("/v1beta1/projects/") {
        let (prefix, tail) = rest.split_once("/models/").ok_or(invalid)?;
        let parts: Vec<_> = prefix.split('/').collect();
        let [project, "locations", location, "publishers", publisher] = parts.as_slice() else {
            return Err(invalid);
        };
        if project.is_empty() || location.is_empty() || publisher.is_empty() {
            return Err(invalid);
        }
        (tail, Some(*publisher))
    } else {
        return Ok(None);
    };
    let (model, action) = tail.rsplit_once(':').ok_or(invalid)?;
    let streaming = match action {
        "generateContent" => false,
        "streamGenerateContent" => true,
        _ => return Err("Unsupported Gemini model action"),
    };
    let mut model = model.replace("%2F", "/").replace("%2f", "/");
    if model.contains(':') || model.split('/').any(str::is_empty) || model.matches('/').count() > 1
    {
        return Err(invalid);
    }
    if let Some(publisher) = publisher
        && !model.contains('/')
    {
        model = format!("{publisher}/{model}");
    }
    Ok(Some(Route::Generate { model, streaming }))
}

fn skip_upstream_header(name: &HeaderName) -> bool {
    name == http::header::CONTENT_TYPE
        || name == http::header::ACCEPT
        || name.as_str().starts_with("x-goog-")
}

pub async fn handle(
    state: &AppState,
    method: Method,
    path: &str,
    headers: &HeaderMap,
    body: Body,
    route: Route,
) -> Response {
    let Route::Generate { model, streaming } = route else {
        return Json(json!({})).into_response();
    };
    debug!(model = %model, streaming, path = %path, "handling Gemini request");

    let body_bytes = match axum::body::to_bytes(body, state.max_body_bytes).await {
        Ok(bytes) => bytes,
        Err(err) => {
            let message = format!(
                "Failed reading request body (AGY_PROXY_MAX_BODY_BYTES={}): {err}",
                state.max_body_bytes
            );
            warn!(model = %model, path = %path, error = %message, "request body rejected");
            return json_error_response(StatusCode::PAYLOAD_TOO_LARGE, &message);
        }
    };

    let model_for_translate = model.clone();
    let translated = tokio::task::spawn_blocking(move || {
        let value = gemini_to_responses_request(&model_for_translate, streaming, &body_bytes)?;
        drop(body_bytes);
        serde_json::to_vec(&value).map_err(|e| e.to_string())
    })
    .await;

    let encoded_body = match translated {
        Ok(Ok(body)) => body,
        Ok(Err(message)) => {
            warn!(model = %model, path = %path, error = %message, "Gemini request translation error");
            return json_error_response(StatusCode::BAD_REQUEST, &message);
        }
        Err(_) => {
            return json_error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Request translation failed",
            );
        }
    };

    let upstream_uri = format!("{}/v1/responses", state.upstream_url);
    let prepared = state
        .upstream_request(method, &upstream_uri, headers, skip_upstream_header)
        .await;
    let builder = prepared
        .builder
        .header(http::header::CONTENT_TYPE, "application/json")
        .body(encoded_body);

    if !streaming {
        return handle_unary(&model, &state.keys, prepared.used_cached_key, builder).await;
    }

    stream_gemini_response(
        model,
        state.keys.clone(),
        prepared.used_cached_key,
        builder,
        state.stream,
    )
    .await
}

async fn handle_unary(
    model: &str,
    keys: &KeyResolver,
    used_cached_key: bool,
    builder: reqwest::RequestBuilder,
) -> Response {
    let started_at = Instant::now();
    let response = match check_upstream_response(model, keys, used_cached_key, builder.send().await)
        .await
    {
        Ok(resp) => resp,
        Err((status, message)) => return json_error_response(status, &message),
    };
    let Ok(value) = response.json::<Value>().await else {
        warn!(model = %model, "invalid JSON in unary Gateway Responses reply");
        return json_error_response(StatusCode::BAD_GATEWAY, "Invalid Gateway Responses JSON");
    };
    match responses_to_gemini_unary(&value) {
        Ok(value) => {
            debug!(
                model = %model,
                elapsed_ms = started_at.elapsed().as_millis() as u64,
                "completed unary Gemini request"
            );
            Json(value).into_response()
        }
        Err(ResponseError(code, message)) => {
            warn!(model = %model, code, error = %message, "unary Gemini response translation error");
            json_error_response(
                StatusCode::from_u16(code).unwrap_or(StatusCode::BAD_GATEWAY),
                &message,
            )
        }
    }
}

// agy can coalesce thought parts and keep only the first call's signature. Carry
// the original signed text, including empty/redacted blocks, in that one slot.
#[derive(Default, Serialize, Deserialize)]
pub(super) struct TurnSignature {
    reasoning: Vec<Thought>,
    calls: Vec<Option<String>>,
}

#[derive(Serialize, Deserialize)]
pub(super) struct Thought {
    text: String,
    encrypted: Option<String>,
    /// Number of non-thought visible/call items emitted before this reasoning block
    /// in the original Responses output array, so replay restores exact interleaving
    /// (including leading redacted/empty-text thinking before assistant text).
    #[serde(default)]
    before_non_thought: usize,
}

impl TurnSignature {
    const PREFIX: &'static [u8] = b"agyv1:";

    fn pack(&self) -> Value {
        let mut bytes = Self::PREFIX.to_vec();
        serde_json::to_writer(&mut bytes, self).expect("signature contains only strings");
        STANDARD.encode(bytes).into()
    }

    pub(super) fn unpack(value: &Value) -> Option<Self> {
        let bytes = STANDARD.decode(value.as_str()?).ok()?;
        serde_json::from_slice(bytes.strip_prefix(Self::PREFIX)?).ok()
    }

    pub(super) fn attach(mut self, parts: &mut Vec<Value>) {
        // Gateway can mirror the same Google signature on a synthetic reasoning
        // item and a call. Only replay the authoritative per-call copy.
        let calls: HashSet<_> = self.calls.iter().flatten().collect();
        for thought in &mut self.reasoning {
            if thought
                .encrypted
                .as_ref()
                .is_some_and(|e| calls.contains(e))
            {
                thought.encrypted = None;
            }
        }
        self.reasoning
            .retain(|t| !t.text.is_empty() || t.encrypted.is_some());
        if !self.reasoning.iter().any(|t| t.encrypted.is_some()) {
            self.reasoning.clear();
        }
        if self.reasoning.is_empty() && calls.is_empty() {
            return;
        }
        if self.calls.is_empty() {
            parts.push(json!({"thought":true,"text":"","thoughtSignature":self.pack()}));
            return;
        }
        for (i, part) in parts
            .iter_mut()
            .filter(|p| p.get("functionCall").is_some())
            .enumerate()
        {
            if i == 0 {
                part["thoughtSignature"] = self.pack();
            } else if self.calls[i].is_some() && self.calls[i] != self.calls[0] {
                part["thoughtSignature"] = Self {
                    reasoning: vec![],
                    calls: vec![self.calls[i].clone()],
                }
                .pack();
            }
        }
    }
}
