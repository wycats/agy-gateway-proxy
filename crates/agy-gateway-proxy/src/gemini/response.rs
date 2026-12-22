use super::{Thought, TurnSignature};
use crate::sse::{
    MAX_PENDING_WHITESPACE_BYTES, SseDecoder, SseEvent, agy_sse_error_frame, responses_error,
};
use bytes::Bytes;
use serde_json::{Value, json};
use std::collections::HashSet;

#[derive(Debug)]
pub struct ResponseError(pub u16, pub String);

impl ResponseError {
    fn upstream(value: &Value) -> Self {
        let (code, message) = responses_error(value);
        Self(code, message.into())
    }
}

impl From<&str> for ResponseError {
    fn from(message: &str) -> Self {
        Self(502, message.into())
    }
}

fn usage_metadata(usage: &Value) -> Value {
    let input = usage["input_tokens"].as_u64().unwrap_or_default();
    let output = usage["output_tokens"].as_u64().unwrap_or_default();
    let thoughts = usage["output_tokens_details"]["reasoning_tokens"]
        .as_u64()
        .unwrap_or_default();
    json!({
        "promptTokenCount": input,
        "candidatesTokenCount": output.saturating_sub(thoughts),
        "thoughtsTokenCount": thoughts,
        "cachedContentTokenCount": usage["input_tokens_details"]["cached_tokens"].as_u64().unwrap_or_default(),
        "totalTokenCount": input.saturating_add(output),
    })
}

fn candidate(parts: Vec<Value>) -> Value {
    let mut result = json!({"candidates":[{"index":0,"content":{"role":"model"}}]});
    result["candidates"][0]["content"]["parts"] = Value::Array(parts);
    result
}

fn function_call(item: &Value) -> Result<Value, ResponseError> {
    let name = item["name"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or("Missing Responses function name")?;
    let args = match item["arguments"].as_str() {
        Some("") => json!({}),
        Some(raw) => serde_json::from_str::<Value>(raw)
            .map_err(|_| "Malformed Responses function arguments")?,
        None => return Err("Missing Responses function arguments".into()),
    };
    if !args.is_object() {
        return Err("Expected Responses function arguments object".into());
    }
    let mut part = json!({"functionCall":{"name":name,"args":args}});
    if let Some(id) = item["call_id"].as_str() {
        part["functionCall"]["id"] = id.into();
    }
    Ok(part)
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Kind {
    Thought,
    Text,
    Refusal,
}

#[derive(Default)]
struct Output {
    streamed_ids: HashSet<(String, Kind)>,
    streamed_indices: HashSet<(Option<u64>, Kind)>,
    pending: String,
    visible: bool,
}

impl Output {
    fn emit(&mut self, kind: Kind, text: &str) -> Option<Value> {
        if text.is_empty() {
            return None;
        }
        if kind == Kind::Thought {
            return Some(json!({"thought":true,"text":text}));
        }
        if !self.visible
            && kind == Kind::Text
            && self.pending.len() + text.len() < MAX_PENDING_WHITESPACE_BYTES
            && text.trim().is_empty()
        {
            self.pending.push_str(text);
            return None;
        }
        self.visible = true;
        let mut full = std::mem::take(&mut self.pending);
        full.push_str(text);
        Some(json!({"text":full}))
    }

    fn flush_whitespace(&mut self, parts: &mut Vec<Value>) {
        if !self.pending.is_empty() {
            parts.push(json!({"text":std::mem::take(&mut self.pending)}));
        }
    }

    fn snapshot_text(
        &mut self,
        parts: &mut Vec<Value>,
        item_id: Option<&str>,
        index: u64,
        kind: Kind,
        text: &str,
    ) {
        let already_streamed = if let Some(id) = item_id.filter(|s| !s.is_empty()) {
            self.streamed_ids.contains(&(id.to_owned(), kind))
                || (self.streamed_ids.is_empty()
                    && (self.streamed_indices.contains(&(Some(index), kind))
                        || self.streamed_indices.contains(&(None, kind))))
        } else {
            self.streamed_indices.contains(&(Some(index), kind))
                || self.streamed_indices.contains(&(None, kind))
        };
        if !already_streamed {
            parts.extend(self.emit(kind, text));
        }
    }

    // Unary and streaming share one terminal conversion. Construct the whole
    // batch before exposing any executable calls (a later call may be invalid).
    fn finish(&mut self, response: &Value, status: &str) -> Result<Value, ResponseError> {
        if !response["error"].is_null() || status == "failed" || response["status"] == "failed" {
            return Err(ResponseError::upstream(response));
        }
        let finish = match status {
            "completed" => "STOP",
            "incomplete" => match response["incomplete_details"]["reason"].as_str() {
                Some("max_output_tokens") => "MAX_TOKENS",
                Some("content_filter") => "SAFETY",
                Some("pause_turn") => "OTHER",
                _ => return Err("Unknown Responses incomplete reason".into()),
            },
            _ => return Err("Unexpected Responses status".into()),
        };
        let output = response["output"]
            .as_array()
            .ok_or("Missing terminal Responses output")?;
        // Gateway normally strips output_index after sorting the terminal array.
        let mut ordered: Vec<_> = output
            .iter()
            .enumerate()
            .map(|(i, item)| (item["output_index"].as_u64().unwrap_or(i as u64), item))
            .collect();
        ordered.sort_by_key(|(i, _)| *i);
        let mut parts = Vec::new();
        let mut signature = TurnSignature::default();
        let mut non_thought_count = 0usize;
        for (index, item) in ordered {
            let item_id = item["id"].as_str();
            let encrypted = item["encrypted_content"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            match item["type"].as_str() {
                Some("reasoning") => {
                    let text: String = item["content"]
                        .as_array()
                        .filter(|v| !v.is_empty())
                        .or_else(|| item["summary"].as_array())
                        .into_iter()
                        .flatten()
                        .filter_map(|p| p["text"].as_str())
                        .collect();
                    self.snapshot_text(&mut parts, item_id, index, Kind::Thought, &text);
                    signature.reasoning.push(Thought {
                        text,
                        encrypted,
                        before_non_thought: non_thought_count,
                    });
                }
                Some("message") => {
                    for part in item["content"]
                        .as_array()
                        .ok_or("Missing Responses message content")?
                    {
                        let (kind, field) = match part["type"].as_str() {
                            Some("output_text") => (Kind::Text, "text"),
                            Some("refusal") => (Kind::Refusal, "refusal"),
                            _ => continue,
                        };
                        let text = part[field]
                            .as_str()
                            .ok_or("Invalid Responses message text")?;
                        self.snapshot_text(&mut parts, item_id, index, kind, text);
                        if !text.is_empty() {
                            non_thought_count += 1;
                        }
                    }
                }
                Some("function_call") => {
                    self.flush_whitespace(&mut parts);
                    self.visible = true;
                    parts.push(function_call(item)?);
                    signature.calls.push(encrypted);
                    non_thought_count += 1;
                }
                Some(_) => (), // Hosted tools, e.g. web_search_call, don't execute locally.
                None => return Err("Invalid terminal Responses output item".into()),
            }
        }
        if finish != "STOP" {
            self.flush_whitespace(&mut parts);
        }
        signature.attach(&mut parts);
        let mut result = candidate(parts);
        let candidate = &mut result["candidates"][0];
        candidate["finishReason"] = finish.into();
        if finish == "OTHER" {
            candidate["finishMessage"] = "Unsupported resumable Responses pause_turn".into();
        }
        for provider in ["google", "vertex"] {
            let grounding = &response["provider_metadata"][provider]["groundingMetadata"];
            if !grounding.is_null() {
                candidate["groundingMetadata"] = grounding.clone();
                break;
            }
        }
        if response["usage"].is_object() {
            result["usageMetadata"] = usage_metadata(&response["usage"]);
        }
        Ok(result)
    }
}

pub fn responses_to_gemini_unary(response: &Value) -> Result<Value, ResponseError> {
    Output::default().finish(response, response["status"].as_str().unwrap_or("completed"))
}

enum Terminal {
    Completed,
    Incomplete,
    Failed,
}

#[derive(Default)]
pub struct ResponsesToGeminiSse {
    decoder: SseDecoder,
    output: Output,
    terminal: Option<Terminal>,
    deferred_from: Option<u64>,
}

impl ResponsesToGeminiSse {
    pub fn done(&self) -> bool {
        self.terminal.is_some()
    }

    pub fn fail(&mut self, message: &str) -> Option<Bytes> {
        if self.done() {
            return None;
        }
        self.terminal = Some(Terminal::Failed);
        Some(agy_sse_error_frame(502, message))
    }

    pub fn push(&mut self, mut chunk: &[u8]) -> Vec<Bytes> {
        let mut frames = Vec::new();
        while !self.done() {
            let event = match self.decoder.next(&mut chunk) {
                Ok(Some(event)) => event,
                Ok(None) => break,
                Err(message) => {
                    frames.extend(self.fail(message));
                    break;
                }
            };
            match self.translate(event) {
                Ok(Some(value)) => frames.push(Bytes::from(format!("data: {value}\n\n"))),
                Ok(None) => (),
                Err(ResponseError(code, message)) => {
                    self.terminal = Some(Terminal::Failed);
                    frames.push(agy_sse_error_frame(code, &message));
                }
            }
        }
        frames
    }

    fn translate(&mut self, frame: SseEvent) -> Result<Option<Value>, ResponseError> {
        let event: Value =
            serde_json::from_str(&frame.data).map_err(|_| "Malformed Responses SSE JSON")?;
        let label = frame
            .event
            .as_deref()
            .filter(|s| !s.is_empty() && *s != "message");
        if label == Some("error") || !event["error"].is_null() {
            return Err(ResponseError::upstream(&event));
        }
        let ty = event["type"]
            .as_str()
            .or(label)
            .ok_or("Missing Responses event type")?;
        if label.is_some_and(|name| name != ty) {
            return Err("Inconsistent Responses SSE event type".into());
        }
        let index = event["output_index"].as_u64();
        let kind = match ty {
            "response.completed" | "response.incomplete" => {
                let status = ty.trim_start_matches("response.");
                let response = &event["response"];
                if response["status"].as_str().is_some_and(|s| s != status) {
                    return Err("Inconsistent terminal Responses status".into());
                }
                let value = self.output.finish(response, status)?;
                self.terminal = Some(if status == "completed" {
                    Terminal::Completed
                } else {
                    Terminal::Incomplete
                });
                return Ok(Some(value));
            }
            "response.failed" | "error" => return Err(ResponseError::upstream(&event)),
            "response.output_item.added" | "response.output_item.done"
                if event["item"]["type"] == "function_call" =>
            {
                // Following content must not overtake the deferred call. It will
                // be emitted in order from the authoritative terminal snapshot.
                let i = index.unwrap_or_default();
                self.deferred_from = Some(self.deferred_from.map_or(i, |old| old.min(i)));
                return Ok(None);
            }
            "response.reasoning.delta" | "response.reasoning_summary_text.delta" => Kind::Thought,
            "response.output_text.delta" => Kind::Text,
            "response.refusal.delta" => Kind::Refusal,
            _ => return Ok(None),
        };
        let delta = event["delta"].as_str().ok_or("Invalid Responses delta")?;
        if delta.is_empty()
            || self
                .deferred_from
                .is_some_and(|i| index.is_none_or(|idx| idx > i))
        {
            return Ok(None);
        }
        if let Some(item_id) = event["item_id"].as_str().filter(|s| !s.is_empty()) {
            self.output.streamed_ids.insert((item_id.to_owned(), kind));
        } else {
            self.output.streamed_indices.insert((index, kind));
        }
        Ok(self
            .output
            .emit(kind, delta)
            .map(|part| candidate(vec![part])))
    }
}
